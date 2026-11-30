use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

use crate::config::{DogmaConfig, PipelineConfig, PipelineType, VersionScheme};
use crate::git;
use crate::infra::output as infra_output;
use crate::infra::output::EnvCreds;
use crate::{log_dim, log_info, log_step};

#[derive(Debug, Clone)]
pub enum Mode {
  New,
  Latest,
  Version(String),
  Interactive,
}

pub struct PipelineOptions {
  pub env: String,
  pub pipeline_name: Option<String>,
  pub mode: Mode,
  pub skip_infra: bool,
  pub refetch: bool,
  pub commit_msg: Option<String>,
}

pub fn run(repo_root: &Path, opts: PipelineOptions) -> Result<()> {
  // -----------------------------------------------------------------------
  // Step 0: load + validate config, find pipeline
  // -----------------------------------------------------------------------
  log_step!("pipeline [0/6] load config");
  let config = crate::config::normalize::normalize(repo_root)?;
  crate::config::validate::validate(&config)?;

  // The first positional is normally the env, but a pipeline name with an
  // `env` attribute may be given alone: `dogma deploy publish --new`.
  let (env, pipeline_name) =
    match (opts.env.clone(), opts.pipeline_name.clone()) {
      (env, Some(name)) => (env, Some(name)),
      (first, None) => {
        let is_env = config.env.contains(&first);
        let matched = config.pipeline.iter().find(|p| p.name == first);
        match (is_env, matched) {
          (true, Some(_)) => bail!(
            "'{first}' is both an env and a pipeline in dogma.yml — run \
           'dogma deploy <env> {first}'"
          ),
          (true, None) => (first, None),
          (false, Some(p)) => {
            let env = p.env.clone().ok_or_else(|| {
              anyhow::anyhow!(
                "pipeline '{first}' has no env attribute — run \
               'dogma deploy <env> {first}'"
              )
            })?;
            (env, Some(first))
          }
          (false, None) => bail!(
            "'{first}' is neither an env nor a pipeline declared in dogma.yml"
          ),
        }
      }
    };

  // When no pipelines are declared in dogma.yml a default nixos pipeline is
  // used. When exactly one is declared the pipeline name may be omitted;
  // with several declared it is required.
  let pipeline = if config.pipeline.is_empty() {
    if let Some(name) = &pipeline_name {
      bail!("pipeline '{name}' given but dogma.yml declares no pipelines");
    }
    PipelineConfig {
      name: "default".to_string(),
      pipeline_type: PipelineType::Nixos,
      version_prefix: "deploy".to_string(),
      version_scheme: VersionScheme::Calver,
      version_script: None,
      deployed_prefix: "deployed".to_string(),
      command: None,
      env: None,
      hooks: config.hooks.clone(),
    }
  } else {
    let available = || {
      config
        .pipeline
        .iter()
        .map(|p| p.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
    };
    match &pipeline_name {
      Some(name) => config
        .pipeline
        .iter()
        .find(|p| p.name == *name)
        .ok_or_else(|| {
          anyhow::anyhow!(
            "pipeline '{}' not found in dogma.yml (available: {})",
            name,
            available()
          )
        })?
        .clone(),
      None if config.pipeline.len() == 1 => config.pipeline[0].clone(),
      None => bail!(
        "multiple pipelines declared — run 'dogma deploy {env} <pipeline>' \
         (available: {})",
        available()
      ),
    }
  };

  // How to invoke this deploy from the command line, for error hints.
  let deploy_hint = if config.pipeline.is_empty() {
    format!("dogma deploy {env}")
  } else {
    format!("dogma deploy {env} {}", pipeline.name)
  };

  config.ensure_env(&env)?;

  // -----------------------------------------------------------------------
  // Step 1: dirty tree check
  // -----------------------------------------------------------------------
  log_step!("pipeline [1/6] dirty tree check");
  let repo = git::open(repo_root)?;
  let dirty = git::dirty_files(&repo, true)?;

  let original_ref = git::current_ref(&repo)?;
  let mut detached = false;
  let mut created_deploy_commit = false; // true once dogma owns a commit to amend into

  if !dirty.is_empty() {
    super::warn_dirty("pipeline", &dirty);

    if !matches!(opts.mode, Mode::New) {
      bail!("working tree is dirty — commit or stash your changes before promoting a version");
    }

    super::commit_dirty(
      &repo,
      &dirty,
      opts.commit_msg.clone(),
      "pipeline",
      "deploying",
      "chore: pre-deploy snapshot",
    )?;
    created_deploy_commit = true;
  }

  // -----------------------------------------------------------------------
  // Step 2: resolve version
  // -----------------------------------------------------------------------
  log_step!("pipeline [2/6] resolve version");

  let version = match &opts.mode {
    Mode::New => {
      let v = resolve_new_version(&repo, &pipeline, repo_root)?;
      log_info!("pipeline new version: {v}");
      v
    }
    Mode::Version(tag) => {
      if !git::tag_exists(&repo, tag)? {
        bail!("version tag not found: {tag}");
      }
      log_info!("pipeline promoting: {tag}");
      git::checkout_tag(&repo, tag)?;
      detached = true;
      tag.clone()
    }
    Mode::Latest => {
      let tags = git::list_pipeline_tags(&repo, &pipeline.version_prefix)?;
      let tag = tags.into_iter().next().ok_or_else(|| {
        anyhow::anyhow!(
          "no {}/v* tags found — run '{deploy_hint} --new' first",
          pipeline.version_prefix
        )
      })?;
      log_info!("pipeline latest: {tag}");
      git::checkout_tag(&repo, &tag)?;
      detached = true;
      tag
    }
    Mode::Interactive => {
      let tags_with_date =
        git::list_pipeline_tags_with_date(&repo, &pipeline.version_prefix)?;
      if tags_with_date.is_empty() {
        bail!(
          "no {}/v* tags found — run '{deploy_hint} --new' first",
          pipeline.version_prefix
        );
      }
      let items: Vec<String> = tags_with_date
        .iter()
        .enumerate()
        .map(|(i, (t, date))| {
          let date_part = if date.is_empty() {
            String::new()
          } else {
            format!("  {date}")
          };
          if i == 0 {
            format!("{t}{date_part}  (latest)")
          } else {
            format!("{t}{date_part}")
          }
        })
        .collect();

      let idx = dialoguer::Select::with_theme(&crate::log::select_theme())
        .with_prompt(format!("select version to deploy to '{}'", env))
        .items(&items)
        .default(0)
        .max_length(10)
        .interact_on(&dialoguer::console::Term::stderr())?;
      let tag = tags_with_date[idx].0.clone();
      log_info!("pipeline selected: {tag}");
      git::checkout_tag(&repo, &tag)?;
      detached = true;
      tag
    }
  };

  let guard = DetachGuard {
    repo_root,
    original_ref: original_ref.clone(),
    detached,
  };

  // -----------------------------------------------------------------------
  // Step 3: pre-deploy hooks (--new only)
  // -----------------------------------------------------------------------
  log_step!("pipeline [3/6] pre-deploy hooks");

  if matches!(opts.mode, Mode::New) {
    run_hooks(
      "pre-deploy",
      &pipeline.hooks.pre_deploy.clone(),
      repo_root,
      &version,
      &env,
      &pipeline.name,
    )?;

    if !absorb_changes(&repo, created_deploy_commit, &version, "hook changes")?
    {
      log_dim!("pipeline hooks made no tracked changes");
    }
  } else {
    log_dim!("pipeline pre-deploy hooks skipped (promotion)");
  }

  // -----------------------------------------------------------------------
  // Step 4: run deploy command
  // -----------------------------------------------------------------------
  log_step!("pipeline [4/6] deploy");
  let is_new = matches!(opts.mode, Mode::New);
  let ctx = DeployCtx {
    config: &config,
    repo_root,
    env: &env,
    version: &version,
    pipeline_name: &pipeline.name,
    is_new,
    skip_infra: opts.skip_infra,
    refetch: opts.refetch,
  };

  let deployed_targets = match &pipeline.pipeline_type {
    PipelineType::Nixos => {
      // Write infra cache + encrypt secrets first (no SSH yet), then commit
      // before touching any host — a failed nixos-rebuild should never leave
      // encrypted secrets dirty on disk with no git record of them.
      let all_env_creds = infra_output::resolve_all_env_creds(&config)?;
      prepare_nixos_deploy(&ctx, &all_env_creds)?;

      if is_new {
        absorb_changes(
          &repo,
          created_deploy_commit,
          &version,
          "deploy changes",
        )?;
      }

      deploy_nixos_hosts(&ctx, &all_env_creds)?
    }
    PipelineType::Custom => {
      run_custom_command(
        &pipeline,
        ctx.repo_root,
        ctx.env,
        ctx.version,
        ctx.pipeline_name,
      )?;

      // Custom commands are a single opaque step — commit whatever they
      // produced after the fact, same as before.
      if is_new {
        absorb_changes(
          &repo,
          created_deploy_commit,
          &version,
          "deploy changes",
        )?;
      }

      vec![]
    }
  };

  // -----------------------------------------------------------------------
  // Step 5: git tags + push
  // -----------------------------------------------------------------------
  log_step!("pipeline [5/6] release tag");
  release_tag(
    &repo,
    &version,
    &env,
    &pipeline,
    &deployed_targets,
    is_new,
    config.git.push,
  )?;

  // -----------------------------------------------------------------------
  // Step 6: post-deploy hooks
  // -----------------------------------------------------------------------
  log_step!("pipeline [6/6] post-deploy hooks");
  run_hooks(
    "post-deploy",
    &pipeline.hooks.post_deploy.clone(),
    repo_root,
    &version,
    &env,
    &pipeline.name,
  )?;

  // Drop explicitly so branch restoration (and its log line) happens before
  // the final success line, which must always print last.
  drop(guard);

  if config.pipeline.is_empty() {
    log_step!("pipeline succeeded: {env} ({version})");
  } else {
    log_step!("pipeline succeeded: {env} ({version}) [{}]", pipeline.name);
  }

  Ok(())
}

/// Commit changes made mid-pipeline (hooks, secret generation), folding them
/// into the deploy commit when dogma already owns one. Returns true when
/// anything was committed.
///
/// Untracked files count: on a machine's first deploy the encrypted secrets
/// and `.sops.yaml` are new files, and a flake only sees tracked files — left
/// out here, nixos-rebuild would build a system without its secrets. The
/// commit itself stages everything not ignored (`add_all "*"`), so the check
/// must see the same set.
fn absorb_changes(
  repo: &git2::Repository,
  created_deploy_commit: bool,
  version: &str,
  what: &str,
) -> Result<bool> {
  let dirty = git::dirty_files(repo, true)?;
  if dirty.is_empty() {
    return Ok(false);
  }
  if created_deploy_commit {
    git::amend_all(repo)?;
    log_info!("pipeline folded {what} into deploy commit");
  } else {
    git::commit_all(repo, &format!("chore: release {version}"))?;
    log_info!("pipeline committed: chore: release {version}");
  }
  Ok(true)
}

// ---------------------------------------------------------------------------
// Version resolution
// ---------------------------------------------------------------------------

fn resolve_new_version(
  repo: &git2::Repository,
  pipeline: &PipelineConfig,
  repo_root: &Path,
) -> Result<String> {
  match &pipeline.version_scheme {
    VersionScheme::Calver => git::next_calver(repo, &pipeline.version_prefix),
    VersionScheme::Semver => git::next_semver(repo, &pipeline.version_prefix),
    VersionScheme::Custom => {
      let script = pipeline.version_script.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
          "pipeline '{}': version_scheme = custom requires version_script",
          pipeline.name
        )
      })?;
      git::next_custom(script, &pipeline.version_prefix, repo_root)
    }
  }
}

// ---------------------------------------------------------------------------
// Deploy command runner — dispatches on pipeline type
// ---------------------------------------------------------------------------

struct DeployCtx<'a> {
  config: &'a DogmaConfig,
  repo_root: &'a Path,
  env: &'a str,
  version: &'a str,
  pipeline_name: &'a str,
  is_new: bool,
  skip_infra: bool,
  refetch: bool,
}

fn run_custom_command(
  pipeline: &PipelineConfig,
  repo_root: &Path,
  env: &str,
  version: &str,
  pipeline_name: &str,
) -> Result<()> {
  let cmd = pipeline.command.as_deref().ok_or_else(|| {
    anyhow::anyhow!("pipeline '{}': missing command", pipeline.name)
  })?;

  let cmd = cmd
    .replace("{env}", env)
    .replace("{version}", version)
    .replace("{pipeline}", pipeline_name);

  log_info!("pipeline running: {cmd}");

  let mut parts = cmd.split_whitespace();
  let exe = parts
    .next()
    .ok_or_else(|| anyhow::anyhow!("pipeline command is empty"))?;
  let args: Vec<&str> = parts.collect();

  let status = Command::new(exe)
    .args(&args)
    .current_dir(repo_root)
    .env("DOGMA_ENV", env)
    .env("DOGMA_VERSION", version)
    .env("DOGMA_PIPELINE", pipeline_name)
    .status()
    .with_context(|| format!("failed to run pipeline command: {cmd}"))?;

  if !status.success() {
    bail!(
      "pipeline command failed (exit {}): {cmd}",
      status.code().unwrap_or(-1)
    );
  }

  Ok(())
}

/// Refreshes infra cache and (on `--new`) generates + encrypts secrets.
/// Writes files to disk but never touches a host over SSH, so the pipeline
/// can commit the result before anything is actually deployed.
fn prepare_nixos_deploy(
  ctx: &DeployCtx<'_>,
  all_env_creds: &[EnvCreds],
) -> Result<()> {
  use super::nixos;

  let config = ctx.config;
  let repo_root = ctx.repo_root;
  let env = ctx.env;
  let is_new = ctx.is_new;
  let skip_infra = ctx.skip_infra;
  let refetch = ctx.refetch;

  nixos::check_all_deps()?;

  let all_envs: Vec<String> = config.env.clone();

  // Infra cache
  let cache_path = |e: &str| repo_root.join(format!(".dogma/cache/{e}.json"));

  if skip_infra {
    log_dim!("pipeline --skip-infra: using existing cache");
    for e in &all_envs {
      let cache = cache_path(e);
      if !cache.exists() {
        bail!("--skip-infra set but no cache found for env '{e}'");
      }
    }
  }

  let envs_to_refresh: Vec<&str> = if skip_infra {
    vec![]
  } else if is_new {
    if refetch {
      for e in &all_envs {
        let _ = std::fs::remove_file(cache_path(e));
      }
      all_envs.iter().map(String::as_str).collect()
    } else {
      all_envs
        .iter()
        .map(String::as_str)
        .filter(|e| *e == env || !nixos::cache_is_usable(&cache_path(e)))
        .collect()
    }
  } else {
    if refetch {
      let _ = std::fs::remove_file(cache_path(env));
    }
    vec![env]
  };

  for e in envs_to_refresh {
    if nixos::config_needs_infra(config, e) {
      let creds = infra_output::lookup_creds(all_env_creds, e);
      infra_output::refresh_with_creds(config, repo_root, e, None, creds)?;
    } else {
      log_dim!("pipeline no from:infra refs for {e} — skipping");
    }
  }

  // Sops + secrets (--new only)
  if is_new {
    crate::sops::generate::run(config, repo_root, all_env_creds)?;
    for e in &all_envs {
      crate::sops::secrets::generate(config, repo_root, e)?;
    }
    nixos::encrypt_secrets(config, repo_root, &all_envs, all_env_creds)?;
  } else {
    nixos::verify_secrets_committed(config, repo_root, env)?;
  }

  Ok(())
}

/// SSHes into each target host and runs the actual deploy. Must only be
/// called after any secrets/config changes from `prepare_nixos_deploy` have
/// been committed.
fn deploy_nixos_hosts(
  ctx: &DeployCtx<'_>,
  all_env_creds: &[EnvCreds],
) -> Result<Vec<String>> {
  use super::nixos;

  let config = ctx.config;
  let env = ctx.env;

  let infra_creds = infra_output::lookup_creds(all_env_creds, env);
  let mut deployed_targets: Vec<String> = Vec::new();
  let order = deploy_order(config)?;
  if order.len() > 1 {
    log_dim!("pipeline deploy order: {}", order.join(" → "));
  }

  for host in order {
    log_step!("pipeline host {host}");
    let target =
      nixos::deploy_host(config, ctx.repo_root, host, env, infra_creds)?;
    deployed_targets.push(target);
  }

  Ok(deployed_targets)
}

/// Resolves the order machines are deployed in: a dependency always deploys
/// before the machines that declare it in `depends-on`, and machines not
/// otherwise constrained keep their dogma.yml order.
///
/// Stable Kahn: repeatedly take the first machine, in declaration order,
/// whose dependencies have all been deployed. `validate` has already
/// rejected unknown references and cycles, so this is defensive only.
fn deploy_order(config: &DogmaConfig) -> Result<Vec<&str>> {
  let mut order: Vec<&str> = Vec::with_capacity(config.machines.len());
  let mut placed: HashSet<&str> = HashSet::new();

  while order.len() < config.machines.len() {
    let next = config.machines.iter().find(|(host, machine)| {
      !placed.contains(host.as_str())
        && machine.depends_on.names().iter().all(|dep| {
          // An unknown dependency cannot block: validate has rejected it,
          // and treating it as satisfied keeps this from deadlocking.
          placed.contains(dep.as_str())
            || !config.machines.contains_key(dep.as_str())
        })
    });

    let Some((host, _)) = next else {
      let remaining: Vec<&str> = config
        .machines
        .keys()
        .map(String::as_str)
        .filter(|h| !placed.contains(h))
        .collect();
      bail!(
        "unresolvable depends-on between machines: {} — check for a cycle in dogma.yml",
        remaining.join(", ")
      );
    };

    placed.insert(host.as_str());
    order.push(host.as_str());
  }

  Ok(order)
}

// ---------------------------------------------------------------------------
// Hook runner
// ---------------------------------------------------------------------------

fn run_hooks(
  hook_name: &str,
  hooks: &[String],
  repo_root: &Path,
  version: &str,
  env: &str,
  pipeline_name: &str,
) -> Result<()> {
  if hooks.is_empty() {
    log_dim!("pipeline no hooks.{hook_name} defined — skipping");
    return Ok(());
  }
  for hook in hooks {
    let hook = hook
      .replace("{env}", env)
      .replace("{version}", version)
      .replace("{pipeline}", pipeline_name);
    let mut parts = hook.split_whitespace();
    let cmd = parts.next().unwrap_or("");
    let args: Vec<&str> = parts.collect();
    let hook_path = repo_root.join(cmd);
    if !hook_path.exists() {
      bail!("hook not found: {cmd}");
    }
    log_info!("pipeline running {hook_name} hook: {hook}");
    let status = Command::new(&hook_path)
      .args(&args)
      .env("DOGMA_VERSION", version)
      .env("DOGMA_ENV", env)
      .env("DOGMA_PIPELINE", pipeline_name)
      .status()
      .with_context(|| format!("failed to run hook: {hook}"))?;
    if !status.success() {
      bail!("{hook_name} hook failed: {hook}");
    }
  }
  Ok(())
}

// ---------------------------------------------------------------------------
// Tag management
// ---------------------------------------------------------------------------

fn release_tag(
  repo: &git2::Repository,
  version: &str,
  env: &str,
  pipeline: &PipelineConfig,
  deployed_targets: &[String],
  is_new: bool,
  push: bool,
) -> Result<()> {
  let version_suffix = version
    .strip_prefix(&format!("{}/", pipeline.version_prefix))
    .unwrap_or(version);
  let deployed_tag =
    format!("{}-{}-{}", pipeline.deployed_prefix, env, version_suffix);

  let timestamp = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ");
  let gen_summary = fetch_nix_generations(deployed_targets);
  let tag_msg = format!(
    "env={env}{} deployed-at={timestamp}",
    if gen_summary.is_empty() {
      String::new()
    } else {
      format!(" {gen_summary}")
    }
  );

  if !push {
    log_dim!("pipeline git.push is false — commits and tags stay local");
  }

  if is_new {
    if push {
      git::push_commits(repo)?;
    }

    if git::tag_exists(repo, version)? {
      bail!("tag '{version}' already exists");
    }
    log_info!("pipeline creating annotated tag {version}");
    git::create_annotated_tag(repo, version, &tag_msg)?;
    if push {
      git::push_tag(repo, version)?;
    }
  }

  if git::tag_exists(repo, &deployed_tag)? {
    log_dim!("pipeline tag '{deployed_tag}' already exists — skipping");
  } else {
    log_info!("pipeline creating tag {deployed_tag}");
    git::create_lightweight_tag(repo, &deployed_tag)?;
    if push {
      git::push_tag(repo, &deployed_tag)?;
    }
  }

  Ok(())
}

fn fetch_nix_generations(targets: &[String]) -> String {
  targets
    .iter()
    .filter_map(|target| {
      let out = Command::new("ssh")
        .args([
          "-o", "ConnectTimeout=10",
          "-o", "BatchMode=yes",
          target,
          "sudo nix-env --list-generations --profile /nix/var/nix/profiles/system 2>/dev/null | tail -1 | awk '{print $1}'",
        ])
        .output()
        .ok()?;
      let gen = String::from_utf8(out.stdout).ok()?.trim().to_string();
      if gen.is_empty() {
        Some(format!("{target}=gen?"))
      } else {
        Some(format!("{target}=gen{gen}"))
      }
    })
    .collect::<Vec<_>>()
    .join(" ")
}

// ---------------------------------------------------------------------------
// RAII guard: restore git branch on drop if we detached
// ---------------------------------------------------------------------------

struct DetachGuard<'a> {
  repo_root: &'a Path,
  original_ref: String,
  detached: bool,
}

impl Drop for DetachGuard<'_> {
  fn drop(&mut self) {
    if self.detached {
      if let Ok(repo) = git::open(self.repo_root) {
        let _ = git::restore_ref(&repo, &self.original_ref);
        log_info!("pipeline restored branch: {}", self.original_ref);
      }
    }
  }
}

#[cfg(test)]
mod absorb_tests {
  use super::absorb_changes;
  use std::path::Path;

  /// Repository with one commit (README) and a committer identity.
  fn repo_with_commit(dir: &Path) -> git2::Repository {
    let repo = git2::Repository::init(dir).unwrap();
    {
      let mut cfg = repo.config().unwrap();
      cfg.set_str("user.name", "test").unwrap();
      cfg.set_str("user.email", "test@example.com").unwrap();
    }
    std::fs::write(dir.join("README"), "x\n").unwrap();
    {
      let mut index = repo.index().unwrap();
      index.add_path(Path::new("README")).unwrap();
      index.write().unwrap();
      let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
      let sig = repo.signature().unwrap();
      repo
        .commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
        .unwrap();
    }
    repo
  }

  fn head_has(repo: &git2::Repository, path: &str) -> bool {
    let tree = repo.head().unwrap().peel_to_tree().unwrap();
    tree.get_path(Path::new(path)).is_ok()
  }

  fn commit_count(repo: &git2::Repository) -> usize {
    let mut walk = repo.revwalk().unwrap();
    walk.push_head().unwrap();
    walk.count()
  }

  #[test]
  fn first_deploy_commits_new_secret_files() {
    // Only untracked files changed: the first deploy of a machine.
    let dir = tempfile::tempdir().unwrap();
    let repo = repo_with_commit(dir.path());
    std::fs::create_dir_all(dir.path().join("nix/secrets/prod/m")).unwrap();
    std::fs::write(dir.path().join("nix/secrets/prod/m/g.yaml"), "k: v\n")
      .unwrap();
    std::fs::write(dir.path().join("nix/.sops.yaml"), "creation_rules: []\n")
      .unwrap();

    assert!(absorb_changes(
      &repo,
      false,
      "deploy/v26.09.0001",
      "deploy changes"
    )
    .unwrap());
    assert!(head_has(&repo, "nix/secrets/prod/m/g.yaml"));
    assert!(head_has(&repo, "nix/.sops.yaml"));
    assert_eq!(commit_count(&repo), 2);
  }

  #[test]
  fn new_files_fold_into_existing_deploy_commit() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo_with_commit(dir.path());
    std::fs::write(dir.path().join("new.yaml"), "k: v\n").unwrap();

    assert!(absorb_changes(
      &repo,
      true,
      "deploy/v26.09.0001",
      "deploy changes"
    )
    .unwrap());
    assert!(head_has(&repo, "new.yaml"));
    assert_eq!(commit_count(&repo), 1, "amended, not a new commit");
  }

  #[test]
  fn clean_tree_commits_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo_with_commit(dir.path());

    assert!(!absorb_changes(
      &repo,
      false,
      "deploy/v26.09.0001",
      "deploy changes"
    )
    .unwrap());
    assert_eq!(commit_count(&repo), 1);
  }
}

#[cfg(test)]
mod tests {
  use super::deploy_order;
  use crate::config::DogmaConfig;

  fn config(machines: &[(&str, &str)]) -> DogmaConfig {
    let body: String = machines
      .iter()
      .map(|(name, deps)| {
        let deps = if deps.is_empty() {
          String::new()
        } else {
          format!("    depends-on: [{deps}]\n")
        };
        format!(
          "  {name}:\n    hostname: h-{name}\n    ip: \"1.2.3.4\"\n{deps}"
        )
      })
      .collect();
    let yml = format!(
      "name: x\nenv: [test]\nadmin: []\nmachines:\n{body}secrets: {{}}\n"
    );
    serde_yaml::from_str(&yml).expect("test yaml should parse")
  }

  #[test]
  fn without_depends_on_declaration_order_is_kept() {
    let cfg = config(&[("a", ""), ("b", ""), ("c", "")]);
    assert_eq!(deploy_order(&cfg).unwrap(), vec!["a", "b", "c"]);
  }

  #[test]
  fn dependency_deploys_before_dependent() {
    let cfg = config(&[("backend", "database"), ("database", "")]);
    assert_eq!(deploy_order(&cfg).unwrap(), vec!["database", "backend"]);
  }

  #[test]
  fn unconstrained_machines_keep_their_place() {
    // `cache` has no dependencies, so it must not be pulled forward past
    // the pair that does — it stays last, as written.
    let cfg =
      config(&[("backend", "database"), ("database", ""), ("cache", "")]);
    assert_eq!(
      deploy_order(&cfg).unwrap(),
      vec!["database", "backend", "cache"]
    );
  }

  #[test]
  fn diamond_resolves_dependencies_first() {
    let cfg = config(&[
      ("top", "left, right"),
      ("left", "base"),
      ("right", "base"),
      ("base", ""),
    ]);
    let order = deploy_order(&cfg).unwrap();
    let pos = |n: &str| order.iter().position(|h| *h == n).unwrap();
    assert!(pos("base") < pos("left"));
    assert!(pos("base") < pos("right"));
    assert!(pos("left") < pos("top"));
    assert!(pos("right") < pos("top"));
    assert_eq!(order.len(), 4);
  }

  #[test]
  fn transitive_chain_is_ordered() {
    let cfg = config(&[("a", "b"), ("b", "c"), ("c", "")]);
    assert_eq!(deploy_order(&cfg).unwrap(), vec!["c", "b", "a"]);
  }

  #[test]
  fn cycle_errors_rather_than_looping() {
    // validate() rejects this first; deploy_order must still not hang.
    let cfg = config(&[("a", "b"), ("b", "a")]);
    let err = deploy_order(&cfg).unwrap_err().to_string();
    assert!(err.contains("unresolvable depends-on"), "got: {err}");
  }

  #[test]
  fn unknown_dependency_does_not_deadlock() {
    let cfg = config(&[("a", "ghost")]);
    assert_eq!(deploy_order(&cfg).unwrap(), vec!["a"]);
  }

  #[test]
  fn backend_before_database_is_corrected() {
    // The motivating case: backend is declared first but depends on the
    // database, so the database must deploy first regardless.
    let cfg = config(&[
      ("server_backend", "server_database"),
      ("server_database", ""),
    ]);
    assert_eq!(
      deploy_order(&cfg).unwrap(),
      vec!["server_database", "server_backend"]
    );
  }
}

#[cfg(test)]
mod release_tag_tests {
  use super::release_tag;
  use crate::config::PipelineConfig;
  use std::path::Path;
  use std::process::Command;

  fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
      .current_dir(dir)
      .args(args)
      .output()
      .unwrap();
    assert!(out.status.success(), "git {args:?} failed: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
  }

  /// Bare remote `origin` and a clone of it on `master`, one commit ahead.
  fn repo_ahead_of_remote(dir: &Path) -> git2::Repository {
    let remote = dir.join("remote.git");
    let work = dir.join("work");
    git(dir, &["init", "--bare", "-b", "master", "remote.git"]);
    git(dir, &["clone", "-q", remote.to_str().unwrap(), "work"]);
    git(&work, &["config", "user.name", "test"]);
    git(&work, &["config", "user.email", "test@example.com"]);
    git(&work, &["config", "commit.gpgsign", "false"]);
    git(&work, &["config", "tag.gpgsign", "false"]);
    git(&work, &["checkout", "-q", "-b", "master"]);
    std::fs::write(work.join("README"), "a\n").unwrap();
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-q", "-m", "init"]);
    git(&work, &["push", "-q", "origin", "master"]);
    std::fs::write(work.join("README"), "b\n").unwrap();
    git(&work, &["commit", "-q", "-am", "chore: release"]);
    git2::Repository::open(&work).unwrap()
  }

  fn pipeline() -> PipelineConfig {
    serde_yaml::from_str("name: p\n").unwrap()
  }

  #[test]
  fn new_release_pushes_branch_and_tags() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo_ahead_of_remote(dir.path());
    let remote = dir.path().join("remote.git");
    let head = git(&dir.path().join("work"), &["rev-parse", "HEAD"]);

    release_tag(
      &repo,
      "deploy/v26.11.0001",
      "test",
      &pipeline(),
      &[],
      true,
      true,
    )
    .unwrap();

    assert_eq!(git(&remote, &["rev-parse", "refs/heads/master"]), head);
    assert_eq!(
      git(&remote, &["tag", "--list"]),
      "deploy/v26.11.0001\ndeployed-test-v26.11.0001"
    );
  }

  #[test]
  fn push_disabled_keeps_branch_and_tags_local() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo_ahead_of_remote(dir.path());
    let work = dir.path().join("work");
    let remote = dir.path().join("remote.git");
    let pushed = git(&remote, &["rev-parse", "refs/heads/master"]);

    release_tag(
      &repo,
      "deploy/v26.11.0001",
      "test",
      &pipeline(),
      &[],
      true,
      false,
    )
    .unwrap();

    assert_eq!(git(&remote, &["rev-parse", "refs/heads/master"]), pushed);
    assert_eq!(git(&remote, &["tag", "--list"]), "");
    assert_eq!(
      git(&work, &["tag", "--list"]),
      "deploy/v26.11.0001\ndeployed-test-v26.11.0001"
    );
  }
}
