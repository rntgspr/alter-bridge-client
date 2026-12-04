//! Confirmed native provider setup with exact-release assets and guarded user-file merges.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use toml_edit::{value, DocumentMut, Item, Table};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

use crate::session::{Layout, Provider};
use crate::{config, Exit};

const OWNER: &str = "rntgspr/alter-bridge-client";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const LIMIT: usize = 1024 * 1024;

#[derive(Deserialize)]
struct Manifest {
    version: String,
    files: BTreeMap<String, String>,
}

#[derive(Serialize)]
struct Record {
    version: String,
    tag: String,
    broker: String,
    mcp_entry_sha256: String,
    files: BTreeMap<String, String>,
}

struct Change {
    path: PathBuf,
    previous: Option<Vec<u8>>,
    next: Vec<u8>,
}

/// Inputs shared by the confirmed setup steps of one managed provider.
struct Context {
    provider: Provider,
    layout: Layout,
    preferences: config::ConfigFile,
    broker: String,
    bin: String,
    tag: String,
    offline_root: Option<PathBuf>,
}

/// Provider file changes and owned obsolete files computed before any write.
struct Plan {
    changes: Vec<Change>,
    obsolete: Vec<(PathBuf, Vec<u8>)>,
    kept_modified: Vec<PathBuf>,
    helper: String,
}

/// Returns `<prefix>` when `running` is `<prefix>/Cellar/alter-bridge/<version>/bin/alter-bridge`.
fn cellar_prefix(running: &Path) -> Option<&Path> {
    if running.ancestors().nth(4).and_then(Path::file_name) != Some("Cellar".as_ref()) {
        return None;
    }
    running.ancestors().nth(5)
}

/// Returns the stable `alter-bridge` path that resolves to the running CLI: the Homebrew
/// `<prefix>/bin/alter-bridge` above a Cellar keg, otherwise the first `PATH` entry linked to it
/// (a development symlink to a build output survives rebuilds).
pub(crate) fn stable_bin() -> Option<PathBuf> {
    let running = std::env::current_exe().and_then(fs::canonicalize).ok()?;

    let cellar = cellar_prefix(&running)
        .map(|prefix| prefix.join("bin/alter-bridge"))
        .filter(|path| fs::canonicalize(path).ok().as_ref() == Some(&running));
    if cellar.is_some() {
        return cellar;
    }

    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("alter-bridge"))
        .find(|path| path != &running && fs::canonicalize(path).ok().as_ref() == Some(&running))
}

/// Returns the real package root bundled beside a Homebrew install, when present.
fn bundled_root(bin: &Path) -> Option<PathBuf> {
    let root = fs::canonicalize(bin.parent()?.join("../share/alter-bridge")).ok()?;
    root.join("native-assets/manifest.json")
        .is_file()
        .then_some(root)
}

/// Accepts only bounded release hooks and safe skill-relative files with one entry per skill.
fn valid_manifest(manifest: &Manifest) -> bool {
    if manifest.files.len() < 3 || manifest.files.len() > 128 {
        return false;
    }
    for hook in [
        "native-assets/claude-hooks.json",
        "native-assets/codex-hooks.json",
    ] {
        if !manifest.files.contains_key(hook) {
            return false;
        }
    }
    let mut skills = std::collections::BTreeSet::new();
    for (path, hash) in &manifest.files {
        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return false;
        }
        if path.starts_with("native-assets/") {
            if path != "native-assets/claude-hooks.json" && path != "native-assets/codex-hooks.json"
            {
                return false;
            }
            continue;
        }
        let parts: Vec<_> = path.split('/').collect();
        if parts.len() < 3
            || parts[0] != "skills"
            || parts[1].is_empty()
            || parts.iter().any(|part| {
                part.is_empty()
                    || *part == "."
                    || *part == ".."
                    || !part
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
            })
        {
            return false;
        }
        skills.insert(parts[1]);
    }
    !skills.is_empty()
        && skills.into_iter().all(|skill| {
            manifest
                .files
                .contains_key(&format!("skills/{skill}/SKILL.md"))
        })
}

/// Previews one provider installation and performs no download or mutation until confirmed.
pub(crate) fn run(args: &[String], home: &Path) -> Result<(), Exit> {
    let usage = || {
        Exit::Usage(
            "usage: alter-bridge config codex|claude|opencode [--assets /absolute/package-root]\n"
                .into(),
        )
    };
    let (provider, offline_root) = match args {
        [provider] => (provider, None),
        [provider, flag, root] if flag == "--assets" => (provider, Some(PathBuf::from(root))),
        _ => return Err(usage()),
    };
    let provider = provider.parse::<Provider>().ok();
    if provider == Some(Provider::OpenCode) && offline_root.is_none() {
        return crate::opencode::configure(home);
    }
    let Some((provider, layout)) =
        provider.and_then(|provider| Some((provider, provider.layout(home)?)))
    else {
        return Err(usage());
    };

    let Some(context) = preflight(provider, layout, offline_root, home)? else {
        return Ok(());
    };
    let assets = load_assets(&context)?;
    let plan = plan(&context, assets)?;
    apply(&context, plan, home)
}

/// Checks broker, policy, binary, and legacy plugin state, previews the changes, and asks for
/// confirmation; returns `None` when the user declines.
fn preflight(
    provider: Provider,
    layout: Layout,
    offline_root: Option<PathBuf>,
    home: &Path,
) -> Result<Option<Context>, Exit> {
    let preferences = config::preferences(home).map_err(Exit::Failure)?;
    let broker = preferences.url.clone().ok_or_else(|| {
        Exit::Failure("save a broker URL with connect before configuring a provider".into())
    })?;
    if broker.contains(['\n', '\r']) {
        return Err(Exit::Failure(
            "broker URL cannot be quoted safely in provider commands".into(),
        ));
    }
    if provider == Provider::Codex {
        for requirements in [
            layout.root.join("requirements.toml"),
            PathBuf::from("/etc/codex/requirements.toml"),
        ] {
            let bytes = if requirements.starts_with("/etc/codex") {
                read_system_policy(&requirements)
            } else {
                read_existing(&requirements)
            }
            .map_err(Exit::Failure)?;
            if let Some(bytes) = bytes {
                let document: DocumentMut = std::str::from_utf8(&bytes)
                    .map_err(|_| Exit::Failure("invalid Codex requirements UTF-8".into()))?
                    .parse()
                    .map_err(|_| Exit::Failure("invalid Codex requirements TOML".into()))?;
                if document
                    .get("allow_managed_hooks_only")
                    .and_then(Item::as_value)
                    .and_then(|value| value.as_bool())
                    == Some(true)
                    || codex_hooks_disabled(&document)
                {
                    return Err(Exit::Failure("Codex managed policy blocks user hooks; request a managed installation instead".into()));
                }
            }
        }
        if let Some(bytes) = read_existing(&layout.mcp).map_err(Exit::Failure)? {
            let document: DocumentMut = std::str::from_utf8(&bytes)
                .map_err(|_| Exit::Failure("invalid Codex config UTF-8".into()))?
                .parse()
                .map_err(|_| Exit::Failure("invalid Codex config TOML".into()))?;
            if codex_hooks_disabled(&document) {
                return Err(Exit::Failure(
                    "Codex user config disables hooks; enable them before native setup".into(),
                ));
            }
        }
    } else if let Some(bytes) = read_existing(&layout.hooks).map_err(Exit::Failure)? {
        let settings: Value = serde_json::from_slice(&bytes)
            .map_err(|_| Exit::Failure("invalid Claude settings JSON".into()))?;
        if claude_hooks_blocked(&settings) {
            return Err(Exit::Failure(
                "Claude settings block user hooks; update policy before native setup".into(),
            ));
        }
    }
    if provider == Provider::Claude {
        for path in [
            PathBuf::from("/Library/Application Support/ClaudeCode/managed-settings.json"),
            PathBuf::from("/etc/claude-code/managed-settings.json"),
        ] {
            if let Some(bytes) = read_system_policy(&path).map_err(Exit::Failure)? {
                let settings: Value = serde_json::from_slice(&bytes)
                    .map_err(|_| Exit::Failure("invalid Claude managed settings JSON".into()))?;
                if claude_hooks_blocked(&settings) {
                    return Err(Exit::Failure(
                        "Claude managed settings block user hooks; request a managed installation"
                            .into(),
                    ));
                }
            }
        }
    }
    let tag = format!("v{VERSION}");
    let bin = stable_bin().ok_or_else(|| {
        Exit::Failure(
            "native setup requires the running CLI at the Homebrew <prefix>/bin/alter-bridge; run `brew install rntgspr/tap/alter-bridge` and run config through that path before configuring hooks".into(),
        )
    })?;
    let offline_root = offline_root.or_else(|| bundled_root(&bin));
    let bin = bin
        .into_os_string()
        .into_string()
        .map_err(|_| Exit::Failure("binary path is not UTF-8".into()))?;
    if bin.contains(['\n', '\r']) {
        return Err(Exit::Failure(
            "binary path cannot be quoted safely in provider commands".into(),
        ));
    }

    let plugin = old_plugin(provider, &layout).map_err(Exit::Failure)?;
    if let Some(root) = &offline_root {
        if !root.is_absolute() {
            return Err(Exit::Usage(
                "--assets requires an absolute package root\n".into(),
            ));
        }
        println!(
            "Source: {} (offline package; exact CLI version)",
            root.display()
        );
    } else {
        println!("Source: https://github.com/{OWNER}/tree/{tag} (exact release tag)");
    }
    println!("Provider: {}; broker: {broker}/mcp", provider.as_str());
    println!(
        "Skills: {}\nHooks: {}\nMCP: {}",
        layout.skill_root.join("skills").display(),
        layout.hooks.display(),
        layout.mcp.display()
    );
    println!(
        "Managed changes: version-matched skills, SessionStart/UserPromptSubmit hooks, alter-bridge HTTP MCP entry and private setup record"
    );
    if plugin {
        return Err(Exit::Failure(format!(
            "enabled old alter-bridge plugin detected; disable its entry in {} before native setup, then run this command again",
            if provider == Provider::Claude {
                "Claude enabledPlugins"
            } else {
                "Codex plugin config"
            }
        )));
    }
    print!("Proceed? [y/N] ");
    io::stdout()
        .flush()
        .map_err(|_| Exit::Failure("cannot print confirmation".into()))?;
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|_| Exit::Failure("cannot read confirmation".into()))?;
    if !answer.trim().eq_ignore_ascii_case("y") {
        println!("declined; no assets downloaded or changed");
        return Ok(None);
    }

    Ok(Some(Context {
        provider,
        layout,
        preferences,
        broker,
        bin,
        tag,
        offline_root,
    }))
}

/// Reads the release manifest and every listed asset, verifying version, file set, and digests.
fn load_assets(context: &Context) -> Result<BTreeMap<String, Vec<u8>>, Exit> {
    let asset = |path: &str| -> Result<Vec<u8>, String> {
        match &context.offline_root {
            Some(root) => read_bundled(root, path),
            None => fetch(&context.tag, path),
        }
    };
    let manifest_bytes = asset("native-assets/manifest.json").map_err(Exit::Failure)?;
    let manifest: Manifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|_| Exit::Failure("release asset manifest is invalid".into()))?;
    if manifest.version != VERSION {
        return Err(Exit::Failure(
            "release asset manifest version does not match the CLI".into(),
        ));
    }
    if !valid_manifest(&manifest) {
        return Err(Exit::Failure(
            "release asset manifest has an unexpected file set".into(),
        ));
    }
    let mut assets = BTreeMap::new();
    for name in manifest.files.keys() {
        let bytes = asset(name).map_err(Exit::Failure)?;
        if digest(&bytes) != manifest.files[name] {
            return Err(Exit::Failure(format!(
                "release asset digest mismatch: {name}"
            )));
        }
        assets.insert(name.clone(), bytes);
    }

    Ok(assets)
}

/// Computes merged hooks, MCP entry, skill files, and owned obsolete files without writing.
fn plan(context: &Context, assets: BTreeMap<String, Vec<u8>>) -> Result<Plan, Exit> {
    let Context {
        provider,
        layout,
        broker,
        bin,
        ..
    } = context;
    let provider = *provider;
    let previous_record = context
        .preferences
        .setup
        .as_ref()
        .and_then(|setup| setup.get(provider.as_str()));
    let recorded = previous_record
        .and_then(|record| record.get("files"))
        .and_then(Value::as_object);
    let previous_broker = previous_record
        .and_then(|record| record.get("broker"))
        .and_then(Value::as_str);
    if let Some(old) = previous_broker {
        let hash = entry_digest(provider, old, &helper_command(bin, old));
        if previous_record
            .and_then(|record| record.get("mcp_entry_sha256"))
            .and_then(Value::as_str)
            != Some(hash.as_str())
        {
            return Err(Exit::Failure(
                "managed MCP ownership record is incomplete or changed".into(),
            ));
        }
    }
    let command = |register: bool| {
        format!(
            "{} hook {}{}",
            shell_quote(bin),
            provider.as_str(),
            if register { " --register-only" } else { "" }
        )
    };
    let hook_asset = format!("native-assets/{}-hooks.json", provider.as_str());
    let template: Value = serde_json::from_slice(&assets[&hook_asset])
        .map_err(|_| Exit::Failure("release hook template is invalid".into()))?;
    let old_hooks = read_existing(&layout.hooks).map_err(Exit::Failure)?;
    let hooks_next =
        merge_hooks(old_hooks.as_deref(), &template, &command).map_err(Exit::Failure)?;
    let helper = helper_command(bin, broker);
    let old_mcp = read_existing(&layout.mcp).map_err(Exit::Failure)?;
    let unowned_entry = old_mcp
        .as_deref()
        .is_some_and(|bytes| has_mcp_entry(provider, bytes));
    let previous_entry = previous_broker
        .or_else(|| (context.offline_root.is_some() && unowned_entry).then_some(broker.as_str()))
        .map(|old| (format!("{old}/mcp"), helper_command(bin, old)));
    let mcp_next = merge_mcp(
        provider,
        old_mcp.as_deref(),
        broker,
        &helper,
        previous_entry.as_ref(),
    )
    .map_err(Exit::Failure)?;

    let mut changes = vec![
        Change {
            path: layout.hooks.clone(),
            previous: old_hooks,
            next: hooks_next,
        },
        Change {
            path: layout.mcp.clone(),
            previous: old_mcp,
            next: mcp_next,
        },
    ];
    for (source, next) in assets {
        if !source.starts_with("skills/") {
            continue;
        }
        let path = layout.skill_root.join(&source);
        let previous = read_existing(&path).map_err(Exit::Failure)?;
        if let Some(old) = &previous {
            if old != &next
                && recorded
                    .and_then(|files| files.get(path.to_str().unwrap_or_default()))
                    .and_then(Value::as_str)
                    != Some(digest(old).as_str())
            {
                return Err(Exit::Failure(format!(
                    "{} has unowned edits; refusing replacement",
                    path.display()
                )));
            }
            if previous_record.is_none() && (context.offline_root.is_none() || old != &next) {
                return Err(Exit::Failure(format!(
                    "{} exists without setup ownership; use matching offline assets for previewed reconciliation",
                    path.display()
                )));
            }
        }
        changes.push(Change {
            path,
            previous,
            next,
        });
    }
    let mut obsolete = Vec::new();
    let mut kept_modified = Vec::new();
    let skills_dir = layout.skill_root.join("skills");
    if let Some(files) = recorded {
        for (path, expected) in files {
            let path = PathBuf::from(path);
            if changes.iter().any(|change| change.path == path) {
                continue;
            }
            let command = provider == Provider::Claude
                && path.parent() == Some(layout.root.join("commands").as_path())
                && path.extension().is_some_and(|extension| extension == "md");
            if !command && !path.starts_with(&skills_dir) {
                continue;
            }
            let Some(bytes) = read_existing(&path).map_err(Exit::Failure)? else {
                continue;
            };
            if expected.as_str() != Some(digest(&bytes).as_str()) {
                kept_modified.push(path);
                continue;
            }
            obsolete.push((path, bytes));
        }
    }

    Ok(Plan {
        changes,
        obsolete,
        kept_modified,
        helper,
    })
}

/// Rechecks every planned file under the config lock, writes the changes, removes owned obsolete
/// files, and saves the private setup record.
fn apply(context: &Context, plan: Plan, home: &Path) -> Result<(), Exit> {
    let Plan {
        changes,
        obsolete,
        kept_modified,
        helper,
    } = plan;
    let provider = context.provider.as_str();
    let broker = context.broker.as_str();
    let skills_dir = context.layout.skill_root.join("skills");
    let mut transaction = config::Transaction::open(home).map_err(Exit::Failure)?;
    if transaction.file.url.as_deref() != Some(broker)
        || transaction.file.setup != context.preferences.setup
    {
        return Err(Exit::Failure(
            "private config changed during setup; retry".into(),
        ));
    }
    for change in &changes {
        if read_existing(&change.path).map_err(Exit::Failure)? != change.previous {
            return Err(Exit::Failure(format!(
                "{} changed during setup; retry",
                change.path.display()
            )));
        }
    }
    for (path, bytes) in &obsolete {
        if read_existing(path).map_err(Exit::Failure)?.as_deref() != Some(bytes.as_slice()) {
            return Err(Exit::Failure(format!(
                "{} changed during setup; retry",
                path.display()
            )));
        }
    }
    let mut files = BTreeMap::new();
    for change in &changes {
        files.insert(
            change.path.to_string_lossy().into_owned(),
            digest(&change.next),
        );
    }
    let mut setup = transaction.file.setup.clone().unwrap_or_else(|| json!({}));
    let map = setup
        .as_object_mut()
        .ok_or_else(|| Exit::Failure("private setup metadata is invalid".into()))?;
    map.insert(
        provider.to_owned(),
        serde_json::to_value(Record {
            version: VERSION.into(),
            tag: context.tag.clone(),
            broker: broker.into(),
            mcp_entry_sha256: entry_digest(context.provider, broker, &helper),
            files,
        })
        .unwrap(),
    );
    let mut changed = Vec::new();
    for change in &changes {
        if change.previous.as_deref() != Some(&change.next) {
            let backup = write_guarded(change).map_err(|error| {
                Exit::Failure(format!(
                    "partial setup; changed {} before failure at {}: {error}",
                    changed.join(", "),
                    change.path.display()
                ))
            })?;
            if let Some(backup) = backup.filter(|_| change.path.starts_with(&skills_dir)) {
                fs::remove_file(backup).ok();
            }
            changed.push(change.path.display().to_string());
        }
    }
    for (path, _) in &obsolete {
        fs::remove_file(path).map_err(|_| {
            Exit::Failure(format!(
                "partial setup; cannot remove owned obsolete file {}",
                path.display()
            ))
        })?;
        if let Some(parent) = path
            .parent()
            .filter(|parent| parent.starts_with(&skills_dir))
        {
            fs::remove_dir(parent).ok();
        }
    }
    for path in &kept_modified {
        eprintln!(
            "kept {}: no longer shipped, but has modified content",
            path.display()
        );
    }
    transaction.file.setup = Some(setup);
    transaction.save().map_err(|error| {
        Exit::Failure(format!(
            "provider files changed, but private metadata save failed: {}",
            error.message
        ))
    })?;
    println!(
        "native {provider} setup installed; reopen {provider} and review hooks with /hooks where supported"
    );
    Ok(())
}

/// Returns SHA-256 for manifest and install metadata comparison.
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Quotes one public path or URL as a POSIX shell argument for provider command fields.
pub(crate) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// Returns the MCP headers-helper command for one broker; its exact text feeds the ownership digest.
fn helper_command(bin: &str, broker: &str) -> String {
    format!(
        "{} mcp headers --url {}",
        shell_quote(bin),
        shell_quote(broker)
    )
}

/// Hashes only the bridge-owned MCP fields, independent of unrelated provider settings.
fn entry_digest(provider: Provider, broker: &str, helper: &str) -> String {
    let entry = if provider == Provider::Claude {
        json!({"type":"http","url":format!("{broker}/mcp"),"headersHelper":helper})
    } else {
        json!({"url":format!("{broker}/mcp"),"http_headers_helper":helper})
    };
    digest(&serde_json::to_vec(&entry).expect("fixed MCP entry serializes"))
}

/// Merges the provider's named MCP entry, keeping unrelated configuration.
fn merge_mcp(
    provider: Provider,
    existing: Option<&[u8]>,
    broker: &str,
    helper: &str,
    previous: Option<&(String, String)>,
) -> Result<Vec<u8>, String> {
    if provider == Provider::Codex {
        merge_codex_mcp(existing, broker, helper, previous)
    } else {
        merge_claude_mcp(existing, broker, helper, previous)
    }
}

/// Reports whether a Claude settings value enables a legacy alter-bridge plugin.
pub(crate) fn claude_plugin_enabled(settings: &Value) -> bool {
    settings
        .get("enabledPlugins")
        .and_then(Value::as_object)
        .is_some_and(|entries| {
            entries
                .iter()
                .any(|(name, enabled)| name.contains("alter-bridge") && enabled == true)
        })
}

/// Reports whether a Codex config enables a legacy alter-bridge plugin; a missing flag means enabled.
pub(crate) fn codex_plugin_enabled(document: &DocumentMut) -> bool {
    document
        .get("plugins")
        .and_then(Item::as_table_like)
        .is_some_and(|entries| {
            entries.iter().any(|(name, item)| {
                name.contains("alter-bridge")
                    && item
                        .get("enabled")
                        .and_then(Item::as_value)
                        .and_then(|value| value.as_bool())
                        .unwrap_or(true)
            })
        })
}

/// Reports whether Claude settings disable all hooks or allow only managed hooks.
pub(crate) fn claude_hooks_blocked(settings: &Value) -> bool {
    settings.get("disableAllHooks").and_then(Value::as_bool) == Some(true)
        || settings
            .get("allowManagedHooksOnly")
            .and_then(Value::as_bool)
            == Some(true)
}

/// Reports whether a Codex TOML document sets `features.hooks = false`.
pub(crate) fn codex_hooks_disabled(document: &DocumentMut) -> bool {
    document
        .get("features")
        .and_then(|features| features.get("hooks"))
        .and_then(Item::as_value)
        .and_then(|value| value.as_bool())
        == Some(false)
}

/// Reports whether provider MCP config bytes declare an `alter-bridge` server entry.
pub(crate) fn has_mcp_entry(provider: Provider, bytes: &[u8]) -> bool {
    if provider == Provider::Codex {
        std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| text.parse::<DocumentMut>().ok())
            .is_some_and(|doc| {
                doc.get("mcp_servers")
                    .and_then(|servers| servers.get("alter-bridge"))
                    .is_some()
            })
    } else {
        serde_json::from_slice::<Value>(bytes)
            .ok()
            .is_some_and(|root| {
                root.get("mcpServers")
                    .and_then(|servers| servers.get("alter-bridge"))
                    .is_some()
            })
    }
}

/// Confirms the installed provider entry still belongs to the saved broker before launching it.
pub(crate) fn verify_managed_entry(provider: Provider, home: &Path) -> Result<(), String> {
    let Some(layout) = provider.layout(home) else {
        return if crate::opencode::enabled(home) {
            Ok(())
        } else {
            Err("OpenCode integration is not recorded for the saved broker; run alter-bridge config opencode".into())
        };
    };
    let preferences = config::preferences(home)?;
    let broker = preferences.url.ok_or("no saved broker URL")?;
    let record = preferences
        .setup
        .as_ref()
        .and_then(|setup| setup.get(provider.as_str()))
        .ok_or("provider native setup is not installed; run alter-bridge config first")?;
    if record.get("broker").and_then(Value::as_str) != Some(&broker) {
        return Err(
            "provider MCP endpoint needs refresh; rerun connect or config and reopen the provider"
                .into(),
        );
    }
    let bin = stable_bin().ok_or("stable alter-bridge binary path not found")?;
    let bin = bin.to_str().ok_or("binary path is not UTF-8")?;
    let helper = helper_command(bin, &broker);
    if record.get("mcp_entry_sha256").and_then(Value::as_str)
        != Some(entry_digest(provider, &broker, &helper).as_str())
    {
        return Err("provider MCP ownership record differs".into());
    }
    let original = read_existing(&layout.mcp)?.ok_or("provider MCP config is missing")?;
    if !has_mcp_entry(provider, &original) {
        return Err("owned alter-bridge MCP entry is missing; run config for previewed repair and reopen the provider".into());
    }
    let previous = (format!("{broker}/mcp"), helper.clone());
    merge_mcp(provider, Some(&original), &broker, &helper, Some(&previous))?;
    Ok(())
}

/// Refreshes one previously owned MCP URL after a broker change, without taking the config lock.
pub(crate) fn refresh_managed_url(
    provider: Provider,
    home: &Path,
    setup: &mut Value,
    broker: &str,
) -> Result<bool, String> {
    let path = provider.layout(home).ok_or("unknown provider")?.mcp;
    let record = setup
        .get_mut(provider.as_str())
        .and_then(Value::as_object_mut)
        .ok_or("provider setup record is absent")?;
    if !record
        .get("files")
        .and_then(Value::as_object)
        .is_some_and(|files| files.contains_key(path.to_string_lossy().as_ref()))
    {
        return Err("provider config root differs from the recorded installation; rerun config for this root".into());
    }
    let previous = record
        .get("broker")
        .and_then(Value::as_str)
        .ok_or("provider setup broker is absent")?
        .to_owned();
    let bin = stable_bin().ok_or("stable alter-bridge binary path not found")?;
    let bin = bin.to_str().ok_or("binary path is not UTF-8")?;
    let old_helper = helper_command(bin, &previous);
    if record.get("mcp_entry_sha256").and_then(Value::as_str)
        != Some(entry_digest(provider, &previous, &old_helper).as_str())
    {
        return Err("provider MCP ownership record differs".into());
    }
    let helper = helper_command(bin, broker);
    let old_entry = (format!("{previous}/mcp"), old_helper);
    let original = read_existing(&path)?;
    if original.is_none() {
        return Err("managed provider MCP file is missing; rerun config".into());
    }
    let next = merge_mcp(
        provider,
        original.as_deref(),
        broker,
        &helper,
        Some(&old_entry),
    )?;
    if original.as_deref() != Some(&next) {
        write_guarded(&Change {
            path: path.clone(),
            previous: original,
            next: next.clone(),
        })?;
    }
    record.insert("broker".into(), Value::String(broker.into()));
    record.insert(
        "mcp_entry_sha256".into(),
        Value::String(entry_digest(provider, broker, &helper)),
    );
    record
        .get_mut("files")
        .and_then(Value::as_object_mut)
        .ok_or("provider setup file record is absent")?
        .insert(
            path.to_string_lossy().into_owned(),
            Value::String(digest(&next)),
        );
    Ok(true)
}

/// Downloads one bounded file from the CLI's exact GitHub tag without fallback.
fn fetch(tag: &str, path: &str) -> Result<Vec<u8>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(
            TlsConfig::builder()
                .provider(TlsProvider::NativeTls)
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .timeout_global(Some(Duration::from_secs(15)))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .into();
    let token = std::env::var("GH_TOKEN")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            std::env::var("GITHUB_TOKEN")
                .ok()
                .filter(|value| !value.is_empty())
        });
    let url = if token.is_some() {
        format!("https://api.github.com/repos/{OWNER}/contents/{path}?ref={tag}")
    } else {
        format!("https://raw.githubusercontent.com/{OWNER}/refs/tags/{tag}/{path}")
    };
    let request = agent
        .get(&url)
        .header("Accept", "application/vnd.github.raw+json")
        .header("User-Agent", "alter-bridge-native-setup");
    let request = if let Some(token) = &token {
        request.header("Authorization", format!("Bearer {token}"))
    } else {
        request
    };
    let mut response = match request.call() {
        Ok(response) => response,
        Err(_) => {
            return Err(format!(
                "cannot fetch {path} from {OWNER} tag {tag}; check tag and GitHub authentication"
            ));
        }
    };
    if response.status() != 200 {
        return Err(format!(
            "GitHub refused {path} at exact tag {tag} (HTTP {}); no fallback was used",
            response.status()
        ));
    }
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read release asset".to_string())?;
    if bytes.len() > LIMIT {
        return Err("release asset exceeds 1 MiB".into());
    }
    Ok(bytes)
}

/// Reads a safe manifest-listed asset from a real, bounded offline package tree.
fn read_bundled(root: &Path, path: &str) -> Result<Vec<u8>, String> {
    if !root.is_absolute()
        || root.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
        || (path != "native-assets/manifest.json" && !valid_manifest_path(path))
    {
        return Err("offline asset path is not allowed".into());
    }
    for ancestor in root
        .ancestors()
        .filter(|ancestor| ancestor != &Path::new("/"))
    {
        let metadata = fs::symlink_metadata(ancestor)
            .map_err(|_| "offline package root is unavailable".to_string())?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err("offline package path must use real directories".into());
        }
    }
    let mut current = root.to_path_buf();
    for component in Path::new(path).components() {
        current.push(component);
        let metadata =
            fs::symlink_metadata(&current).map_err(|_| format!("offline asset missing: {path}"))?;
        if metadata.file_type().is_symlink() {
            return Err(format!("offline asset cannot be a symlink: {path}"));
        }
        if current != root.join(path) && !metadata.is_dir() {
            return Err(format!("offline asset parent is not a directory: {path}"));
        }
    }
    let metadata =
        fs::symlink_metadata(&current).map_err(|_| format!("offline asset missing: {path}"))?;
    if !metadata.is_file() || metadata.len() > LIMIT as u64 {
        return Err(format!(
            "offline asset must be a regular file under 1 MiB: {path}"
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&current)
        .map_err(|_| format!("cannot open offline asset: {path}"))?;
    let opened = file
        .metadata()
        .map_err(|_| format!("cannot inspect offline asset: {path}"))?;
    if !opened.is_file() || opened.len() > LIMIT as u64 {
        return Err(format!("offline asset changed: {path}"));
    }
    let mut bytes = Vec::new();
    file.take((LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| format!("cannot read offline asset: {path}"))?;
    if bytes.len() > LIMIT {
        return Err(format!("offline asset exceeds 1 MiB: {path}"));
    }
    Ok(bytes)
}

/// Rejects traversal, absolute paths, and unexpected asset namespaces before I/O.
fn valid_manifest_path(path: &str) -> bool {
    if matches!(
        path,
        "native-assets/claude-hooks.json" | "native-assets/codex-hooks.json"
    ) {
        return true;
    }
    let parts: Vec<_> = path.split('/').collect();
    parts.len() >= 3
        && parts[0] == "skills"
        && parts.iter().all(|part| {
            !part.is_empty()
                && *part != "."
                && *part != ".."
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
        })
}

/// Reads an existing regular file without following symlinks or accepting oversized data.
fn read_existing(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(format!("cannot safely open {}", path.display())),
    };
    let metadata = file
        .metadata()
        .map_err(|_| format!("cannot inspect {}", path.display()))?;
    let uid = crate::config::uid();
    if !metadata.is_file()
        || metadata.len() > LIMIT as u64
        || metadata.uid() != uid
        || metadata.nlink() != 1
    {
        return Err(format!(
            "{} must be a small owned regular file",
            path.display()
        ));
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| format!("cannot read {}", path.display()))?;
    let named = fs::symlink_metadata(path)
        .map_err(|_| format!("{} changed while being read", path.display()))?;
    if bytes.len() > LIMIT
        || named.dev() != metadata.dev()
        || named.ino() != metadata.ino()
        || named.len() != metadata.len()
        || named.mtime() != metadata.mtime()
        || named.mtime_nsec() != metadata.mtime_nsec()
    {
        return Err(format!("{} changed while being read", path.display()));
    }
    Ok(Some(bytes))
}

/// Reads a root-owned managed policy as a bounded regular file without following a link.
fn read_system_policy(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("cannot safely read managed policy".into()),
    };
    let metadata = file
        .metadata()
        .map_err(|_| "cannot inspect managed policy")?;
    if !metadata.is_file() || metadata.uid() != 0 || metadata.len() > LIMIT as u64 {
        return Err("managed policy must be a small root-owned regular file".into());
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read managed policy")?;
    if bytes.len() > LIMIT {
        return Err("managed policy exceeds size limit".into());
    }
    Ok(Some(bytes))
}

/// Refuses symlinked or non-directory ancestors before a provider destination is created.
fn safe_parent(parent: &Path) -> Result<(), String> {
    for ancestor in parent.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(format!("{} is not a real directory", ancestor.display())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(format!("cannot inspect {}", ancestor.display())),
        }
    }
    Ok(())
}

/// Distinguishes inline hook definitions from Codex's persisted hook trust state.
pub(crate) fn has_inline_codex_hooks(document: &DocumentMut) -> bool {
    document.get("hooks").is_some_and(|hooks| {
        hooks.as_table_like().is_none_or(|table| {
            table
                .iter()
                .any(|(name, value)| name != "state" || value.as_table_like().is_none())
        })
    })
}

/// Finds enabled legacy plugin declarations without changing provider policy.
fn old_plugin(provider: Provider, layout: &Layout) -> Result<bool, String> {
    let bytes = read_existing(&layout.hooks)?;
    if provider == Provider::Claude {
        let settings: Value = bytes
            .as_deref()
            .map(serde_json::from_slice)
            .transpose()
            .map_err(|_| "invalid Claude settings JSON".to_string())?
            .unwrap_or_else(|| json!({}));
        Ok(claude_plugin_enabled(&settings))
    } else {
        let bytes = read_existing(&layout.mcp)?;
        let doc: DocumentMut = bytes
            .as_deref()
            .map(|value| {
                std::str::from_utf8(value)
                    .map_err(|_| "invalid Codex config UTF-8".to_string())?
                    .parse()
                    .map_err(|_| "invalid Codex config TOML".to_string())
            })
            .transpose()?
            .unwrap_or_default();
        if has_inline_codex_hooks(&doc) {
            return Err("Codex config.toml already declares inline hooks; move them to hooks.json before native setup to keep one representation per user layer".into());
        }
        Ok(codex_plugin_enabled(&doc))
    }
}

/// Adds exactly one owned command to each lifecycle event and preserves other handlers.
fn merge_hooks(
    existing: Option<&[u8]>,
    template: &Value,
    command: &dyn Fn(bool) -> String,
) -> Result<Vec<u8>, String> {
    let mut root: Value = existing
        .map(serde_json::from_slice)
        .transpose()
        .map_err(|_| "invalid provider hooks JSON".to_string())?
        .unwrap_or_else(|| json!({}));
    let hooks = root
        .as_object_mut()
        .ok_or("provider hooks root must be an object")?
        .entry("hooks")
        .or_insert_with(|| json!({}));
    let hooks = hooks
        .as_object_mut()
        .ok_or("provider hooks must be an object")?;
    for (event, register) in [("SessionStart", true), ("UserPromptSubmit", false)] {
        let template_group = template
            .get("hooks")
            .and_then(|hooks| hooks.get(event))
            .and_then(Value::as_array)
            .and_then(|groups| groups.first())
            .cloned()
            .ok_or("release hook template misses lifecycle event")?;
        let array = hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or("lifecycle hook must be an array")?;
        let mut owned = template_group;
        owned["hooks"][0]["command"] = Value::String(command(register));
        let matching: Vec<usize> = array
            .iter()
            .enumerate()
            .filter_map(|(index, group)| {
                group
                    .get("hooks")
                    .and_then(Value::as_array)
                    .is_some_and(|handlers| {
                        handlers.iter().any(|handler| {
                            handler
                                .get("command")
                                .and_then(Value::as_str)
                                .is_some_and(|text| {
                                    text.contains("alter-bridge") && text.contains(" hook ")
                                })
                        })
                    })
                    .then_some(index)
            })
            .collect();
        if matching.len() > 1 {
            return Err(format!(
                "multiple existing bridge hooks for {event}; reconcile manually"
            ));
        }
        if let Some(index) = matching.first() {
            if array[*index] != owned {
                return Err(format!(
                    "existing bridge hook for {event} differs from owned definition; reconcile manually"
                ));
            }
        } else {
            array.push(owned);
        }
    }
    serde_json::to_vec_pretty(&root).map_err(|_| "cannot serialize provider hooks".to_string())
}

/// Checks the installed owned hook groups against the bundled release template without writes.
pub(crate) fn verify_hooks(provider: Provider, existing: &[u8]) -> bool {
    let template = if provider == Provider::Codex {
        include_bytes!("../../../native-assets/codex-hooks.json").as_slice()
    } else {
        include_bytes!("../../../native-assets/claude-hooks.json").as_slice()
    };
    let Ok(template) = serde_json::from_slice::<Value>(template) else {
        return false;
    };
    let Some(bin) = stable_bin()
        .as_deref()
        .and_then(Path::to_str)
        .map(shell_quote)
    else {
        return false;
    };
    let command = |register: bool| {
        format!(
            "{bin} hook {}{}",
            provider.as_str(),
            if register { " --register-only" } else { "" }
        )
    };
    let Ok(merged) = merge_hooks(Some(existing), &template, &command) else {
        return false;
    };
    let original: Result<Value, _> = serde_json::from_slice(existing);
    let result: Result<Value, _> = serde_json::from_slice(&merged);
    matches!((original, result), (Ok(before), Ok(after)) if before == after)
}

/// Merges the named Claude user MCP entry while retaining other servers and keys.
fn merge_claude_mcp(
    existing: Option<&[u8]>,
    broker: &str,
    helper: &str,
    previous: Option<&(String, String)>,
) -> Result<Vec<u8>, String> {
    let mut root: Value = existing
        .map(serde_json::from_slice)
        .transpose()
        .map_err(|_| "invalid Claude user config JSON".to_string())?
        .unwrap_or_else(|| json!({}));
    let servers = root
        .as_object_mut()
        .ok_or("Claude user config must be an object")?
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("Claude mcpServers must be an object")?;
    if let Some(current) = servers.get("alter-bridge") {
        let Some((old_url, old_helper)) = previous else {
            return Err("Claude alter-bridge MCP entry exists without setup ownership".into());
        };
        if current != &json!({"type":"http","url":old_url,"headersHelper":old_helper})
            && current
                != &json!({"type":"http","url":format!("{broker}/mcp"),"headersHelper":helper})
        {
            return Err("Claude alter-bridge MCP entry has unowned edits".into());
        }
    }
    servers.insert(
        "alter-bridge".into(),
        json!({"type":"http","url":format!("{broker}/mcp"),"headersHelper":helper}),
    );
    serde_json::to_vec_pretty(&root).map_err(|_| "cannot serialize Claude user config".to_string())
}

/// Merges the named Codex HTTP MCP table without changing unrelated TOML tables.
fn merge_codex_mcp(
    existing: Option<&[u8]>,
    broker: &str,
    helper: &str,
    previous: Option<&(String, String)>,
) -> Result<Vec<u8>, String> {
    let mut doc: DocumentMut = existing
        .map(|bytes| {
            std::str::from_utf8(bytes)
                .map_err(|_| "invalid Codex config UTF-8".to_string())?
                .parse()
                .map_err(|_| "invalid Codex config TOML".to_string())
        })
        .transpose()?
        .unwrap_or_default();
    if !doc.as_table().contains_key("mcp_servers") {
        if previous.is_some() {
            return Err("managed Codex MCP table is missing; rerun config".into());
        }
        doc["mcp_servers"] = Item::Table(Table::new());
    }
    if !doc["mcp_servers"].is_table_like() {
        return Err("Codex mcp_servers must be a table".into());
    }
    if let Some(current) = doc["mcp_servers"].get("alter-bridge") {
        let Some((old_url, old_helper)) = previous else {
            return Err("Codex alter-bridge MCP entry exists without setup ownership".into());
        };
        let current_url = current
            .get("url")
            .and_then(Item::as_value)
            .and_then(|value| value.as_str());
        let current_helper = current
            .get("http_headers_helper")
            .and_then(Item::as_value)
            .and_then(|value| value.as_str());
        let matches_previous = current_url == Some(old_url) && current_helper == Some(old_helper);
        let next_url = format!("{broker}/mcp");
        let matches_next = current_url == Some(next_url.as_str()) && current_helper == Some(helper);

        if (!matches_previous && !matches_next)
            || current.as_table_like().is_none_or(|table| {
                table.iter().any(|(key, item)| match key {
                    "url" | "http_headers_helper" => false,
                    // Codex writes `enabled = true` when the server is toggled on in its UI.
                    "enabled" => item.as_value().and_then(|value| value.as_bool()) != Some(true),
                    _ => true,
                })
            })
        {
            return Err("Codex alter-bridge MCP entry has unowned edits".into());
        }
    }
    let mut table = Table::new();
    table["url"] = value(format!("{broker}/mcp"));
    table["http_headers_helper"] = value(helper);
    doc["mcp_servers"]["alter-bridge"] = if doc["mcp_servers"].is_inline_table() {
        Item::Value(toml_edit::Value::InlineTable(table.into_inline_table()))
    } else {
        Item::Table(table)
    };
    Ok(doc.to_string().into_bytes())
}

/// Writes one guarded provider file with a private temporary, backup and atomic rename; returns the backup path.
fn write_guarded(change: &Change) -> Result<Option<PathBuf>, String> {
    let parent = change
        .path
        .parent()
        .ok_or("provider destination has no parent")?;
    safe_parent(parent)?;
    fs::create_dir_all(parent).map_err(|_| "cannot create provider directory".to_string())?;
    safe_parent(parent)?;
    if read_existing(&change.path)? != change.previous {
        return Err("destination changed during setup".into());
    }
    let mode = 0o600;
    let mut backup_path = None;
    if let Some(old) = &change.previous {
        let backup = change
            .path
            .with_extension(format!("alter-bridge-backup-{}", std::process::id()));
        if backup.exists() {
            return Err("backup path already exists".into());
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&backup)
            .map_err(|_| "cannot create backup".to_string())?;
        file.write_all(old)
            .and_then(|()| file.sync_all())
            .map_err(|_| "cannot persist backup".to_string())?;
        backup_path = Some(backup);
    }
    let temporary = change
        .path
        .with_extension(format!("alter-bridge-{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&temporary)
        .map_err(|_| "cannot create provider temporary".to_string())?;
    let written = file
        .write_all(&change.next)
        .and_then(|()| file.sync_all())
        .map_err(|_| "cannot persist provider temporary".to_string());
    if written.is_err() {
        fs::remove_file(&temporary).ok();
        return Err("cannot persist provider temporary".into());
    }
    if read_existing(&change.path)? != change.previous {
        fs::remove_file(&temporary).ok();
        return Err("destination changed during setup".into());
    }
    if fs::rename(&temporary, &change.path).is_err() {
        fs::remove_file(&temporary).ok();
        return Err("cannot replace provider destination".into());
    }
    fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| "provider file replaced, but directory sync failed".to_string())?;
    Ok(backup_path)
}
