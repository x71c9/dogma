pub mod normalize;
pub mod validate;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Top-level config (dogma.yml raw form)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct DogmaConfig {
  pub name: String,
  pub env: Vec<String>,
  pub admin: Vec<AdminKey>,

  #[serde(default)]
  pub vault: IndexMap<String, VaultEntry>,

  #[serde(default)]
  pub machines: IndexMap<String, Machine>,

  #[serde(default)]
  pub secrets: IndexMap<String, IndexMap<String, SecretLeaf>>,

  #[serde(skip_serializing_if = "Option::is_none")]
  pub infra: Option<InfraBlock>,

  #[serde(default)]
  pub nix: NixBlock,

  #[serde(default)]
  pub deploy: DeployBlock,

  #[serde(default)]
  pub git: GitBlock,

  #[serde(default)]
  pub pipeline: Vec<PipelineConfig>,

  /// Hooks for the implicit default pipeline, used only when `pipeline` is
  /// empty. Ignored (with a warning) when pipelines are declared — each
  /// pipeline defines its own hooks.
  #[serde(default)]
  pub hooks: PipelineHooks,
}

impl DogmaConfig {
  /// Errors unless `env` is one of the declared environments.
  pub fn ensure_env(&self, env: &str) -> anyhow::Result<()> {
    if !self.env.iter().any(|e| e == env) {
      anyhow::bail!("env '{env}' is not declared in dogma.yml");
    }
    Ok(())
  }
}

// ---------------------------------------------------------------------------
// Admin keys
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum AdminKey {
  Gpg { gpg: String },
  Age { age: String },
  Ssh { ssh: String },
}

// ---------------------------------------------------------------------------
// Vault
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VaultEntry {
  /// After normalization: always a per-env map.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub envvar: Option<EnvOrMap>,

  /// After normalization: always a per-env map.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub pass: Option<EnvOrMap>,
}

/// A value that can be either a flat string (same for all envs) or a per-env map.
/// After normalization it is always stored as a per-env map.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum EnvOrMap {
  Flat(String),
  PerEnv(IndexMap<String, String>),
}

impl EnvOrMap {
  pub fn get(&self, env: &str) -> Option<&str> {
    match self {
      EnvOrMap::Flat(s) => Some(s.as_str()),
      EnvOrMap::PerEnv(m) => m.get(env).map(String::as_str),
    }
  }
}

// ---------------------------------------------------------------------------
// Machines
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Machine {
  /// After normalization: always a per-env map.
  pub hostname: HostnameField,

  /// After normalization: always a per-env map of IpEntry.
  pub ip: IpField,

  #[serde(default = "default_root")]
  pub user: String,

  #[serde(default)]
  pub secrets: Vec<String>,

  /// After normalization: always a plain list of machine names.
  #[serde(
    rename = "depends-on",
    default,
    skip_serializing_if = "DependsOn::is_empty"
  )]
  pub depends_on: DependsOn,

  #[serde(skip_serializing_if = "Option::is_none")]
  pub deployer: Option<DeployStrategy>,
}

fn default_root() -> String {
  "root".to_string()
}

/// `depends-on` accepts a bare machine name or a list of them. Normalization
/// collapses the shorthand into `Many`, mirroring `IpField::Shorthand`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum DependsOn {
  One(String),
  Many(Vec<String>),
}

impl Default for DependsOn {
  fn default() -> Self {
    DependsOn::Many(Vec::new())
  }
}

impl DependsOn {
  pub fn is_empty(&self) -> bool {
    match self {
      DependsOn::One(_) => false,
      DependsOn::Many(v) => v.is_empty(),
    }
  }

  /// The declared dependencies, whichever form they were written in.
  pub fn names(&self) -> &[String] {
    match self {
      DependsOn::One(s) => std::slice::from_ref(s),
      DependsOn::Many(v) => v,
    }
  }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum HostnameField {
  Flat(String),
  PerEnv(IndexMap<String, String>),
}

impl HostnameField {
  pub fn get(&self, env: &str, machine_name: &str) -> String {
    match self {
      HostnameField::Flat(s) => s.replace("{env}", env),
      HostnameField::PerEnv(m) => m
        .get(env)
        .cloned()
        .unwrap_or_else(|| machine_name.to_string()),
    }
  }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum IpField {
  /// Shorthand: a single IpEntry applied to all envs.
  Shorthand(IpEntry),
  /// Per-env map.
  PerEnv(IndexMap<String, IpEntry>),
}

impl IpField {
  pub fn get(&self, env: &str) -> Option<&IpEntry> {
    match self {
      IpField::Shorthand(e) => Some(e),
      IpField::PerEnv(m) => m.get(env),
    }
  }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum IpEntry {
  Static(String),
  FromInfra {
    from: String, // "infra"
    unit: String,
    output: String,
  },
}

// ---------------------------------------------------------------------------
// Secrets
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum SecretLeaf {
  FromVault {
    from: String, // "vault"
    #[serde(rename = "ref")]
    vault_ref: String,
  },
  FromInfra {
    from: String, // "infra"
    unit: String,
    output: String,
  },
}

// ---------------------------------------------------------------------------
// Infra block
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct InfraBlock {
  #[serde(default = "default_tofu")]
  pub cli: String,

  #[serde(default = "default_infra_path")]
  pub path: String,

  #[serde(default = "default_var_file")]
  pub var_file: String,

  #[serde(default = "default_backend_config")]
  pub backend_config: String,

  /// Optional override for the S3 backend state key. Supports `{env}` and
  /// `{unit}` placeholders. When absent, defaults to `{env}/{unit}/terraform.tfstate`.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub state_key: Option<String>,

  #[serde(default)]
  pub credentials: IndexMap<String, CredentialValue>,

  /// Optional client-side encryption of the state and plan files (OpenTofu
  /// state encryption, pbkdf2 + aes_gcm). When present, every tofu invocation
  /// receives a generated `TF_ENCRYPTION`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub state_encryption: Option<StateEncryption>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct StateEncryption {
  /// Passphrase of the pbkdf2 key provider (min. 16 characters). Must come
  /// from the vault: a static value would sit in plaintext in dogma.yml.
  pub passphrase: CredentialValue,

  /// Migration of existing plaintext states: adds an `unencrypted` fallback
  /// so they can be read once and written back encrypted. Without it,
  /// `enforced = true` forbids any unencrypted read or write.
  #[serde(default)]
  pub migrate: bool,
}

fn default_tofu() -> String {
  "tofu".to_string()
}
fn default_infra_path() -> String {
  "./infra".to_string()
}
pub fn default_var_file() -> String {
  "variables/{env}/main.tfvars".to_string()
}
pub fn default_backend_config() -> String {
  "variables/{env}/backend.conf".to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum CredentialValue {
  Static(String),
  FromVault {
    from: String, // "vault"
    #[serde(rename = "ref")]
    vault_ref: String,
  },
}

// ---------------------------------------------------------------------------
// Nix block
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NixBlock {
  #[serde(default = "default_nix_path")]
  pub path: String,

  #[serde(default = "default_nix_secrets")]
  pub secrets: String,

  #[serde(default = "default_nix_sops")]
  pub sops: String,
}

impl Default for NixBlock {
  fn default() -> Self {
    Self {
      path: default_nix_path(),
      secrets: default_nix_secrets(),
      sops: default_nix_sops(),
    }
  }
}

fn default_nix_path() -> String {
  "./nix".to_string()
}
fn default_nix_secrets() -> String {
  "./nix/secrets".to_string()
}
fn default_nix_sops() -> String {
  "./nix/.sops.yaml".to_string()
}

// ---------------------------------------------------------------------------
// Deploy block
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct DeployBlock {
  #[serde(default)]
  pub strategy: DeployStrategy,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeployStrategy {
  #[default]
  NixosRebuild,
}

// ---------------------------------------------------------------------------
// Git block
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GitBlock {
  /// Push to every remote: the branch and the version tag after
  /// `deploy --new`, the `deployed-` tag after every deploy, the branch and
  /// the `infra-applied` tag after `infra apply`. `false` keeps commits and
  /// tags local; nothing is pushed.
  #[serde(default = "default_true")]
  pub push: bool,
}

impl Default for GitBlock {
  fn default() -> Self {
    Self {
      push: default_true(),
    }
  }
}

fn default_true() -> bool {
  true
}

// ---------------------------------------------------------------------------
// Pipeline block
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PipelineConfig {
  pub name: String,

  /// Built-in deploy type. Defaults to "custom" (shell command).
  #[serde(default, rename = "type")]
  pub pipeline_type: PipelineType,

  /// Tag namespace prefix, e.g. "deploy" → "deploy/v26.06.0001"
  #[serde(default = "default_version_prefix")]
  pub version_prefix: String,

  #[serde(default)]
  pub version_scheme: VersionScheme,

  /// Path to script that prints the full version string (required when scheme = custom)
  #[serde(skip_serializing_if = "Option::is_none")]
  pub version_script: Option<String>,

  /// Prefix for the "deployed" marker tag, e.g. "deployed" → "deployed-<env>-v26.06.0001"
  #[serde(default = "default_deployed_prefix")]
  pub deployed_prefix: String,

  /// Shell command template (required for type=custom, forbidden for type=nixos).
  /// Supports {env}, {version}, {pipeline} placeholders.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub command: Option<String>,

  /// Optional fixed environment. Lets the pipeline be run by name alone:
  /// `dogma deploy <pipeline>`.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub env: Option<String>,

  #[serde(default)]
  pub hooks: PipelineHooks,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PipelineType {
  #[default]
  Custom,
  Nixos,
}

fn default_version_prefix() -> String {
  "deploy".to_string()
}

fn default_deployed_prefix() -> String {
  "deployed".to_string()
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum VersionScheme {
  /// vYY.MM.NNNN — fully automatic, no input needed
  #[default]
  Calver,
  /// vMAJOR.MINOR.PATCH — dogma prompts patch/minor/major interactively
  Semver,
  /// version_script prints the full tag to stdout
  Custom,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PipelineHooks {
  #[serde(rename = "pre-deploy", default)]
  pub pre_deploy: Vec<String>,

  #[serde(rename = "post-deploy", default)]
  pub post_deploy: Vec<String>,
}
