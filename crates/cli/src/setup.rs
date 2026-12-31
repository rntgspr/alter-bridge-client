//! Confirmed native provider setup with exact-release assets and guarded user-file merges.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use toml_edit::{DocumentMut, Item};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

use crate::session::{Layout, Provider};
use crate::{Exit, config};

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
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp_entry_sha256: Option<String>,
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
    kept_legacy: bool,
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
        "native-assets/kimi-hooks.toml",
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
            if !matches!(
                path.as_str(),
                "native-assets/claude-hooks.json"
                    | "native-assets/codex-hooks.json"
                    | "native-assets/kimi-hooks.toml"
            ) {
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
            "usage: alter-bridge config codex|claude|kimi [--assets /absolute/package-root]\n"
                .into(),
        )
    };
    let (provider, offline_root) = match args {
        [provider] => (provider, None),
        [provider, flag, root] if flag == "--assets" => (provider, Some(PathBuf::from(root))),
        _ => return Err(usage()),
    };
    let provider = provider.parse::<Provider>().map_err(|_| usage())?;
    let layout = provider.layout(home);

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
        if let Some(bytes) = read_existing(&layout.config).map_err(Exit::Failure)? {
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
    } else if provider == Provider::Kimi {
        if let Some(bytes) = read_existing(&layout.config).map_err(Exit::Failure)? {
            std::str::from_utf8(&bytes)
                .map_err(|_| Exit::Failure("invalid Kimi config UTF-8".into()))?
                .parse::<DocumentMut>()
                .map_err(|_| Exit::Failure("invalid Kimi config TOML".into()))?;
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
    println!("Provider: {}; broker: {broker}", provider.as_str());
    println!(
        "Skills: {}\nHooks: {}",
        layout.skill_root.join("skills").display(),
        layout.hooks.display()
    );
    println!(
        "Managed changes: version-matched skills, SessionStart/UserPromptSubmit hooks and private setup record; an old alter-bridge MCP entry is removed only when it matches the recorded ownership digest"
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

/// Returns a digest recorded by any provider for one shared destination.
fn recorded_digest<'a>(context: &'a Context, path: &Path) -> Option<&'a str> {
    context
        .preferences
        .setup
        .as_ref()?
        .as_object()?
        .values()
        .filter_map(|record| record.get("files")?.as_object())
        .find_map(|files| files.get(path.to_string_lossy().as_ref())?.as_str())
}

/// Reports whether another provider still owns one shared destination.
fn recorded_elsewhere(context: &Context, path: &Path) -> bool {
    context
        .preferences
        .setup
        .as_ref()
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|setup| setup.iter())
        .filter(|(provider, _)| provider.as_str() != context.provider.as_str())
        .filter_map(|(_, record)| record.get("files")?.as_object())
        .any(|files| files.contains_key(path.to_string_lossy().as_ref()))
}

/// Computes merged hooks, owned legacy MCP entry removal, skill files, and owned obsolete files without writing.
fn plan(context: &Context, assets: BTreeMap<String, Vec<u8>>) -> Result<Plan, Exit> {
    let Context {
        provider,
        layout,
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
    let command = |register: bool| {
        format!(
            "{} hook {}{}",
            shell_quote(bin),
            provider.as_str(),
            if register { " --register-only" } else { "" }
        )
    };
    let extension = if provider == Provider::Kimi {
        "toml"
    } else {
        "json"
    };
    let hook_asset = format!("native-assets/{}-hooks.{extension}", provider.as_str());
    let old_hooks = read_existing(&layout.hooks).map_err(Exit::Failure)?;
    let hooks_next = if provider == Provider::Kimi {
        merge_kimi_hooks(old_hooks.as_deref(), &assets[&hook_asset], &command)
    } else {
        let template: Value = serde_json::from_slice(&assets[&hook_asset])
            .map_err(|_| Exit::Failure("release hook template is invalid".into()))?;
        merge_hooks(old_hooks.as_deref(), &template, &command)
    }
    .map_err(Exit::Failure)?;

    let mut changes = vec![Change {
        path: layout.hooks.clone(),
        previous: old_hooks,
        next: hooks_next,
    }];
    for (source, next) in assets {
        if !source.starts_with("skills/") {
            continue;
        }
        let path = layout.skill_root.join(&source);
        let previous = read_existing(&path).map_err(Exit::Failure)?;
        if let Some(old) = &previous {
            let owned = recorded_digest(context, &path) == Some(digest(old).as_str());
            if old != &next && !owned {
                return Err(Exit::Failure(format!(
                    "{} has unowned edits; refusing replacement",
                    path.display()
                )));
            }
            if previous_record.is_none()
                && !owned
                && (context.offline_root.is_none() || old != &next)
            {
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
    let mut kept_legacy = false;
    if let Some(bytes) = read_existing(&layout.config).map_err(Exit::Failure)? {
        let recorded = previous_record
            .and_then(|record| record.get("mcp_entry_sha256"))
            .and_then(Value::as_str);
        match remove_owned_entry(provider, &bytes, recorded) {
            Ok(Some(next)) => changes.push(Change {
                path: layout.config.clone(),
                previous: Some(bytes),
                next,
            }),
            Ok(None) => {}
            Err(error) => {
                kept_legacy = true;
                eprintln!("kept {}: {error}", layout.config.display());
            }
        }
    }

    let mut obsolete = Vec::new();
    let mut kept_modified = Vec::new();
    let skills_dir = layout.skill_root.join("skills");
    if let Some(files) = recorded {
        for (path, expected) in files {
            let path = PathBuf::from(path);
            if recorded_elsewhere(context, &path) {
                continue;
            }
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
        kept_legacy,
    })
}

/// Rechecks every planned file under the config lock, writes the changes, removes owned obsolete
/// files, and saves the private setup record.
fn apply(context: &Context, plan: Plan, home: &Path) -> Result<(), Exit> {
    let Plan {
        changes,
        obsolete,
        kept_modified,
        kept_legacy,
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
    for change in changes
        .iter()
        .filter(|change| change.path != context.layout.config)
    {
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
            mcp_entry_sha256: context
                .preferences
                .setup
                .as_ref()
                .and_then(|setup| setup.get(provider))
                .and_then(|record| record.get("mcp_entry_sha256"))
                .and_then(Value::as_str)
                .filter(|_| kept_legacy)
                .map(str::to_owned),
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

/// Returns the legacy `alter-bridge` MCP entry in the JSON shape its ownership digest covered;
/// `Value::Null` marks an entry whose shape the old setup never wrote.
pub(crate) fn legacy_entry(provider: Provider, bytes: &[u8]) -> Option<Value> {
    if provider == Provider::Codex {
        let document: DocumentMut = std::str::from_utf8(bytes).ok()?.parse().ok()?;
        let table = document.get("mcp_servers")?.get("alter-bridge")?;
        let Some(table) = table.as_table_like() else {
            return Some(Value::Null);
        };

        let mut entry = serde_json::Map::new();
        for (key, item) in table.iter() {
            let item = item.as_value();
            if key == "enabled" && item.and_then(|value| value.as_bool()) == Some(true) {
                continue;
            }
            match item.and_then(|value| value.as_str()) {
                Some(text) => entry.insert(key.to_owned(), Value::String(text.to_owned())),
                None => return Some(Value::Null),
            };
        }

        Some(Value::Object(entry))
    } else {
        serde_json::from_slice::<Value>(bytes)
            .ok()?
            .get("mcpServers")?
            .get("alter-bridge")
            .cloned()
    }
}

/// Removes the legacy `alter-bridge` MCP entry only when it matches the recorded ownership digest,
/// keeping every other byte-level setting; `Ok(None)` means no entry exists.
fn remove_owned_entry(
    provider: Provider,
    existing: &[u8],
    recorded: Option<&str>,
) -> Result<Option<Vec<u8>>, String> {
    let Some(entry) = legacy_entry(provider, existing) else {
        return Ok(None);
    };
    let owned = serde_json::to_vec(&entry).map(|bytes| digest(&bytes)).ok();
    if entry.is_null() || recorded.is_none() || owned.as_deref() != recorded {
        return Err("legacy alter-bridge MCP entry is not owned by setup".into());
    }

    if provider == Provider::Codex {
        let mut document: DocumentMut = std::str::from_utf8(existing)
            .map_err(|_| "invalid Codex config UTF-8".to_string())?
            .parse()
            .map_err(|_| "invalid Codex config TOML".to_string())?;
        document["mcp_servers"]
            .as_table_like_mut()
            .ok_or("Codex mcp_servers must be a table")?
            .remove("alter-bridge");

        Ok(Some(document.to_string().into_bytes()))
    } else {
        let mut root: Value = serde_json::from_slice(existing)
            .map_err(|_| "invalid Claude user config JSON".to_string())?;
        root["mcpServers"]
            .as_object_mut()
            .ok_or("Claude mcpServers must be an object")?
            .remove("alter-bridge");

        serde_json::to_vec_pretty(&root)
            .map(Some)
            .map_err(|_| "cannot serialize Claude user config".to_string())
    }
}

/// Checks for a saved broker URL and a local native setup record.
pub(crate) fn verify_native_setup(provider: Provider, home: &Path) -> Result<(), String> {
    let preferences = config::preferences(home)?;
    if preferences.url.is_none() {
        return Err("save a broker URL with alter-bridge connect device first".into());
    }
    if !preferences
        .setup
        .as_ref()
        .and_then(|setup| setup.get(provider.as_str()))
        .is_some_and(Value::is_object)
    {
        return Err(format!(
            "provider native setup is not recorded; run alter-bridge config {}",
            provider.as_str()
        ));
    }

    Ok(())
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
        "native-assets/claude-hooks.json"
            | "native-assets/codex-hooks.json"
            | "native-assets/kimi-hooks.toml"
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
    if provider == Provider::Kimi {
        return Ok(false);
    }
    if provider == Provider::Claude {
        let settings: Value = bytes
            .as_deref()
            .map(serde_json::from_slice)
            .transpose()
            .map_err(|_| "invalid Claude settings JSON".to_string())?
            .unwrap_or_else(|| json!({}));
        Ok(claude_plugin_enabled(&settings))
    } else {
        let bytes = read_existing(&layout.config)?;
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

/// Adds the two owned Kimi lifecycle entries while preserving unrelated TOML and comments.
fn merge_kimi_hooks(
    existing: Option<&[u8]>,
    template: &[u8],
    command: &dyn Fn(bool) -> String,
) -> Result<Vec<u8>, String> {
    let mut document = existing
        .map(|bytes| {
            std::str::from_utf8(bytes)
                .map_err(|_| "invalid Kimi config UTF-8".to_string())?
                .parse::<DocumentMut>()
                .map_err(|_| "invalid Kimi config TOML".to_string())
        })
        .transpose()?
        .unwrap_or_default();
    let template = std::str::from_utf8(template)
        .map_err(|_| "invalid Kimi hook template UTF-8".to_string())?
        .parse::<DocumentMut>()
        .map_err(|_| "invalid Kimi hook template TOML".to_string())?;
    let template_hooks = template["hooks"]
        .as_array_of_tables()
        .ok_or("Kimi hook template must contain an array of tables")?;

    if document.get("hooks").is_none() {
        document["hooks"] = Item::ArrayOfTables(toml_edit::ArrayOfTables::new());
    }
    let hooks = document["hooks"]
        .as_array_of_tables_mut()
        .ok_or("Kimi hooks must be an array of tables")?;
    for (event, register) in [("SessionStart", true), ("UserPromptSubmit", false)] {
        let mut owned = template_hooks
            .iter()
            .find(|entry| entry.get("event").and_then(Item::as_str) == Some(event))
            .cloned()
            .ok_or("release Kimi hook template misses lifecycle event")?;
        owned["command"] = toml_edit::value(command(register));
        let matching: Vec<usize> = hooks
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                (entry.get("event").and_then(Item::as_str) == Some(event)
                    && entry
                        .get("command")
                        .and_then(Item::as_str)
                        .is_some_and(|text| {
                            text.contains("alter-bridge") && text.contains(" hook ")
                        }))
                .then_some(index)
            })
            .collect();
        if matching.len() > 1 {
            return Err(format!(
                "multiple existing bridge hooks for {event}; reconcile manually"
            ));
        }
        if let Some(index) = matching.first() {
            if hooks.get(*index).map(ToString::to_string) != Some(owned.to_string()) {
                return Err(format!(
                    "existing bridge hook for {event} differs from owned definition; reconcile manually"
                ));
            }
        } else {
            hooks.push(owned);
        }
    }

    Ok(document.to_string().into_bytes())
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
    let raw_template: &[u8] = match provider {
        Provider::Codex => include_bytes!("../../../native-assets/codex-hooks.json"),
        Provider::Kimi => include_bytes!("../../../native-assets/kimi-hooks.toml"),
        _ => include_bytes!("../../../native-assets/claude-hooks.json"),
    };
    let template = if provider == Provider::Kimi {
        None
    } else {
        serde_json::from_slice::<Value>(raw_template).ok()
    };
    if provider != Provider::Kimi && template.is_none() {
        return false;
    }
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
    let merged = if provider == Provider::Kimi {
        merge_kimi_hooks(Some(existing), raw_template, &command)
    } else {
        merge_hooks(
            Some(existing),
            template.as_ref().expect("JSON template"),
            &command,
        )
    };
    let Ok(merged) = merged else {
        return false;
    };
    if provider == Provider::Kimi {
        return merged == existing;
    }
    let original: Result<Value, _> = serde_json::from_slice(existing);
    let result: Result<Value, _> = serde_json::from_slice(&merged);
    matches!((original, result), (Ok(before), Ok(after)) if before == after)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns the ownership digest the previous setup recorded for an entry.
    fn owned(entry: &Value) -> String {
        digest(&serde_json::to_vec(entry).unwrap())
    }

    #[test]
    fn kimi_lifecycle_hooks_are_added_independently_and_idempotently() {
        let existing = br#"# keep me
[[hooks]]
event = "SessionStart"
matcher = "startup|resume"
command = "cumaru hooks session --kimi"

[[hooks]]
event = "UserPromptSubmit"
command = "cumaru hooks prompt --kimi"
"#;
        let template = include_bytes!("../../../native-assets/kimi-hooks.toml");
        let command = |register: bool| {
            format!(
                "/opt/homebrew/bin/alter-bridge hook kimi{}",
                if register { " --register-only" } else { "" }
            )
        };

        let merged = merge_kimi_hooks(Some(existing), template, &command).unwrap();
        let remerged = merge_kimi_hooks(Some(&merged), template, &command).unwrap();
        let text = String::from_utf8(merged).unwrap();

        assert_eq!(remerged, text.as_bytes());
        assert!(text.contains("# keep me"));
        assert!(text.contains("cumaru hooks session --kimi"));
        assert!(text.contains("cumaru hooks prompt --kimi"));
        assert_eq!(text.matches("event = \"SessionStart\"").count(), 2);
        assert_eq!(text.matches("event = \"UserPromptSubmit\"").count(), 2);
    }

    #[test]
    fn owned_claude_entry_is_removed_and_unrelated_config_kept() {
        let entry = json!({"type":"http","url":"https://b.example/mcp","headersHelper":"'/bin/abg' mcp headers --url 'https://b.example'"});
        let config = json!({"theme":"dark","mcpServers":{"alter-bridge":entry,"other":{"type":"stdio","command":"x"}}});
        let bytes = serde_json::to_vec(&config).unwrap();

        let next = remove_owned_entry(Provider::Claude, &bytes, Some(&owned(&entry)))
            .unwrap()
            .expect("owned entry removed");
        let next: Value = serde_json::from_slice(&next).unwrap();

        assert_eq!(
            next,
            json!({"theme":"dark","mcpServers":{"other":{"type":"stdio","command":"x"}}})
        );
    }

    #[test]
    fn owned_codex_entry_is_removed_and_unrelated_toml_kept() {
        let entry = json!({"url":"https://b.example/mcp","http_headers_helper":"helper"});
        let text = "# keep me\nmodel = \"x\"\n\n[mcp_servers.other]\ncommand = \"y\"\n\n[mcp_servers.alter-bridge]\nurl = \"https://b.example/mcp\"\nhttp_headers_helper = \"helper\"\nenabled = true\n";

        let next = remove_owned_entry(Provider::Codex, text.as_bytes(), Some(&owned(&entry)))
            .unwrap()
            .expect("owned entry removed");
        let next = String::from_utf8(next).unwrap();

        assert!(next.contains("# keep me"));
        assert!(next.contains("model = \"x\""));
        assert!(next.contains("[mcp_servers.other]"));
        assert!(!next.contains("alter-bridge"));
    }

    #[test]
    fn edited_or_unrecorded_entries_are_kept() {
        let entry = json!({"type":"http","url":"https://b.example/mcp","headersHelper":"h"});
        let edited = json!({"mcpServers":{"alter-bridge":{"type":"http","url":"https://b.example/mcp","headersHelper":"changed"}}});
        let bytes = serde_json::to_vec(&edited).unwrap();

        assert!(remove_owned_entry(Provider::Claude, &bytes, Some(&owned(&entry))).is_err());
        assert!(remove_owned_entry(Provider::Claude, &bytes, None).is_err());
        assert_eq!(
            remove_owned_entry(Provider::Claude, b"{\"mcpServers\":{}}", None).unwrap(),
            None
        );
    }
}
