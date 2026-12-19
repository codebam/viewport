// SPDX-License-Identifier: GPL-3.0-or-later
//
// User shell extensions: directory discovery, manifest validation, strict
// path containment, and content-fingerprinted revisions for live hot-reload.
//
// Each extension lives in its own subdirectory `<dir>/<id>/` containing an
// `extension.json` manifest plus local JavaScript (and optional CSS) assets.
// The compositor discovers and validates them, resolves every asset path to a
// canonical `file://` URL strictly contained inside the extension's directory,
// and pushes `extensions.list` / `extensions.changed` events to the shell.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::Deserialize;
use viewport_ipc::event::{ExtensionSlot, ShellExtension};

/// Maximum length of an extension identifier.
const MAX_ID_LEN: usize = 64;

/// Maximum manifest size accepted from disk (256 KiB).
const MAX_MANIFEST_BYTES: u64 = 256 * 1024;

/// Maximum asset file size hashed for content fingerprinting (4 MiB).
/// Larger assets fall back to `(len, mtime)` metadata fingerprinting so a
/// huge file cannot stall the compositor loop.
const MAX_HASH_BYTES: u64 = 4 * 1024 * 1024;

/// Policy controlling which discovered extensions are active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    /// Master switch. False disables all user shell extensions.
    pub enabled: bool,
    /// IDs explicitly enabled (overrides `"enabled": false` in `extension.json`).
    pub enable: Vec<String>,
    /// IDs explicitly disabled (wins over both `enable` and manifest `enabled`).
    pub disable: Vec<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            enabled: true,
            enable: Vec::new(),
            disable: Vec::new(),
        }
    }
}

/// On-disk `extension.json` manifest inside `<root>/<id>/`.
#[derive(Debug, Deserialize)]
struct Manifest {
    id: String,
    #[serde(default)]
    name: Option<String>,
    slot: ExtensionSlot,
    script: String,
    #[serde(default)]
    style: Option<String>,
    #[serde(default = "default_enabled")]
    enabled: bool,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    options: Option<serde_json::Value>,
}

fn default_enabled() -> bool {
    true
}

/// Default user extension root: `$XDG_CONFIG_HOME/viewport/extensions` or
/// `$HOME/.config/viewport/extensions`.
pub fn default_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir).join("viewport/extensions"));
        }
    }
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".config/viewport/extensions"))
}

/// Default extension root directories as a `Vec` (empty only if neither
/// `XDG_CONFIG_HOME` nor `HOME` is set).
pub fn default_dirs() -> Vec<PathBuf> {
    default_dir().into_iter().collect()
}

/// Whether `id` is a safe, canonical extension identifier:
/// 1..=64 ASCII chars, starting with `[A-Za-z0-9]`, containing only
/// `[A-Za-z0-9_-]`. Never allows `.`, `..`, path separators, or whitespace.
pub fn valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_ID_LEN {
        return false;
    }
    bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Resolve an extension-relative asset path and strictly verify containment
/// inside `canonical_ext_dir`.
///
/// Rejects:
/// - empty paths, NUL bytes, and URL schemes (`://`),
/// - absolute paths and any `..` parent traversal components,
/// - symlinks or paths that canonicalize outside `canonical_ext_dir`,
/// - missing files or non-regular files (e.g. directories).
pub fn verify_asset_path(canonical_ext_dir: &Path, relative: &str) -> anyhow::Result<PathBuf> {
    let trimmed = relative.trim();
    anyhow::ensure!(!trimmed.is_empty(), "asset path is empty");
    anyhow::ensure!(!trimmed.contains('\0'), "asset path contains NUL byte");
    anyhow::ensure!(
        !trimmed.contains("://"),
        "remote or scheme URLs are not allowed in extension manifests"
    );

    let rel_path = Path::new(trimmed);
    anyhow::ensure!(
        !rel_path.is_absolute(),
        "extension asset path must be relative to the extension directory"
    );
    let mut normal_components = 0usize;
    let mut has_cur_dir = false;
    for component in rel_path.components() {
        match component {
            Component::Normal(_) => normal_components += 1,
            Component::CurDir => has_cur_dir = true,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                anyhow::bail!("path traversal is not allowed in extension asset path {trimmed:?}");
            }
        }
    }

    let candidate = canonical_ext_dir.join(rel_path);
    // A single normal component names a direct child of an already-canonical
    // directory. If it is a regular file and not a symlink, its canonical path
    // is this join; the canonicalize walk would only repeat what the metadata
    // check below already established. Symlinks, nested paths and missing
    // files still go through canonicalize so containment is checked in full.
    if normal_components == 1 && !has_cur_dir {
        if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
            if meta.file_type().is_file() {
                return Ok(candidate);
            }
        }
    }
    let canonical = std::fs::canonicalize(&candidate)
        .map_err(|e| anyhow::anyhow!("cannot resolve asset {trimmed:?}: {e}"))?;
    anyhow::ensure!(
        canonical.starts_with(canonical_ext_dir),
        "asset {trimmed:?} escapes extension directory {}",
        canonical_ext_dir.display()
    );
    let meta = std::fs::metadata(&canonical)
        .map_err(|e| anyhow::anyhow!("cannot stat asset {trimmed:?}: {e}"))?;
    anyhow::ensure!(meta.is_file(), "asset {trimmed:?} is not a regular file");
    Ok(canonical)
}

/// Build a `file://` URL with a cache-busting revision query parameter.
pub fn asset_file_url(canonical_path: &Path, revision: &str) -> String {
    format!(
        "file://{}?v={}",
        crate::config::encode_path(&canonical_path.to_string_lossy()),
        revision
    )
}

/// FNV-1a 64-bit hash state (zero external dependencies).
struct Fnv64(u64);

impl Fnv64 {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn write_file(&mut self, path: &Path) {
        self.write(path.to_string_lossy().as_bytes());
        self.write(&[0xff]);
        if let Ok(meta) = std::fs::metadata(path) {
            self.write(&meta.len().to_le_bytes());
            if let Ok(modified) = meta.modified() {
                if let Ok(dur) = modified.duration_since(std::time::UNIX_EPOCH) {
                    self.write(&dur.as_secs().to_le_bytes());
                    self.write(&dur.subsec_nanos().to_le_bytes());
                }
            }
            if meta.len() <= MAX_HASH_BYTES {
                if let Ok(contents) = std::fs::read(path) {
                    self.write(&contents);
                }
            }
        }
        self.write(&[0xfe]);
    }

    fn finish_hex(self) -> String {
        format!("{:016x}", self.0)
    }
}

/// Maximum roots kept in [`ScanCache`], so scanning many transient directories
/// does not retain their listings forever.
const MAX_CACHED_ROOTS: usize = 64;

/// Metadata of a directory, enough to notice an added, removed or renamed
/// child without invoking `read_dir` again.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DirSignature {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

fn dir_signature(path: &Path) -> std::io::Result<DirSignature> {
    let meta = std::fs::metadata(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Ok(DirSignature {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            modified: meta.modified().ok(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        })
    }
    #[cfg(not(unix))]
    {
        Ok(DirSignature {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

/// One extension-root child directory in the shape the discovery loop needs.
#[derive(Debug, Clone)]
struct ScannedChild {
    /// Path as `read_dir` reported it, for warning messages.
    path: PathBuf,
    canonical_dir: PathBuf,
    /// Whether the directory is a symlink resolving outside the root.
    escapes: bool,
}

#[derive(Debug, Clone)]
struct CachedRoot {
    signature: DirSignature,
    children: Vec<ScannedChild>,
}

/// Cached directory listings for extension roots.
///
/// Editing a file inside an extension directory does not change the root's
/// own metadata, so its child list is reused while the files are still read
/// and re-fingerprinted every scan. Adding or removing a child changes the
/// directory's metadata and forces a fresh `read_dir`, preserving what hot
/// reload observes.
#[derive(Default)]
struct ScanCache {
    roots: HashMap<PathBuf, CachedRoot>,
    #[cfg(test)]
    read_dirs: usize,
    #[cfg(test)]
    child_canonicalizes: usize,
}

fn scan_root_children(cache: &mut ScanCache, canonical_root: &Path) -> Option<Vec<ScannedChild>> {
    #[cfg(test)]
    {
        cache.read_dirs += 1;
    }
    #[cfg(not(test))]
    let _ = cache;
    let entries = std::fs::read_dir(canonical_root).ok()?;
    let mut entries: Vec<(PathBuf, std::fs::FileType)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                return None;
            }
            let path = entry.path();
            let file_type = entry
                .file_type()
                .or_else(|_| std::fs::symlink_metadata(&path).map(|meta| meta.file_type()))
                .ok()?;
            Some((path, file_type))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut children = Vec::new();
    for (path, file_type) in entries {
        let canonical_dir = if file_type.is_dir() {
            // The parent is canonical and this entry is not a symlink, so the
            // canonical path is the parent joined with its own name.
            let Some(name) = path.file_name() else {
                continue;
            };
            canonical_root.join(name)
        } else if file_type.is_symlink() {
            // A symlink may point at a directory inside or outside the root;
            // only directory targets are walked, and canonicalisation is what
            // makes the containment check meaningful.
            if !std::fs::metadata(&path)
                .map(|meta| meta.is_dir())
                .unwrap_or(false)
            {
                continue;
            }
            #[cfg(test)]
            {
                cache.child_canonicalizes += 1;
            }
            match std::fs::canonicalize(&path) {
                Ok(dir) => dir,
                Err(_) => continue,
            }
        } else {
            continue;
        };
        let escapes = !canonical_dir.starts_with(canonical_root);
        children.push(ScannedChild {
            path,
            canonical_dir,
            escapes,
        });
    }
    Some(children)
}

static SCAN_CACHE: OnceLock<Mutex<ScanCache>> = OnceLock::new();

fn scan_cache() -> &'static Mutex<ScanCache> {
    SCAN_CACHE.get_or_init(|| Mutex::new(ScanCache::default()))
}

/// Discover and validate all enabled user shell extensions across `dirs`.
///
/// Invalid manifests, escaping symlinks, missing scripts, or unknown slots are
/// logged and skipped individually so one broken extension never breaks the
/// rest or prevents the compositor from starting.
///
/// `force_gen` > 0 appends a reload counter to the revision of `force_id` (or
/// all extensions when `force_id` is `None`) so explicit `extensions.reload`
/// requests always trigger a fresh load in the shell even when bytes did not
/// change.
pub fn discover(
    dirs: &[PathBuf],
    policy: &Policy,
    force_gen: u64,
    force_id: Option<&str>,
) -> Vec<ShellExtension> {
    if !policy.enabled {
        return Vec::new();
    }
    let mut cache = scan_cache().lock().unwrap_or_else(|e| e.into_inner());
    discover_with_cache(&mut cache, dirs, policy, force_gen, force_id)
}

fn discover_with_cache(
    cache: &mut ScanCache,
    dirs: &[PathBuf],
    policy: &Policy,
    force_gen: u64,
    force_id: Option<&str>,
) -> Vec<ShellExtension> {
    if !policy.enabled {
        return Vec::new();
    }

    let mut found: Vec<ShellExtension> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();

    for root in dirs {
        let Ok(canonical_root) = std::fs::canonicalize(root) else {
            continue;
        };
        let signature = dir_signature(&canonical_root).ok();
        let cached = signature.as_ref().and_then(|signature| {
            cache
                .roots
                .get(&canonical_root)
                .filter(|cached| &cached.signature == signature)
                .map(|cached| cached.children.clone())
        });
        let children = match cached {
            Some(children) => children,
            None => {
                let Some(children) = scan_root_children(cache, &canonical_root) else {
                    continue;
                };
                if let Some(signature) = signature {
                    if cache.roots.len() >= MAX_CACHED_ROOTS
                        && !cache.roots.contains_key(&canonical_root)
                    {
                        if let Some(evict) = cache.roots.keys().next().cloned() {
                            cache.roots.remove(&evict);
                        }
                    }
                    cache.roots.insert(
                        canonical_root.clone(),
                        CachedRoot {
                            signature,
                            children: children.clone(),
                        },
                    );
                }
                children
            }
        };

        for child in children {
            if child.escapes {
                tracing::warn!(
                    "shell extension: skipping {} (escapes extensions directory {})",
                    child.path.display(),
                    canonical_root.display()
                );
                continue;
            }
            let canonical_ext_dir = child.canonical_dir;

            let manifest_rel = "extension.json";
            let manifest_path = match verify_asset_path(&canonical_ext_dir, manifest_rel) {
                Ok(path) => path,
                Err(_) => {
                    // Subdirectory without extension.json: silently ignore unless
                    // extension.json exists and failed containment/stat.
                    if canonical_ext_dir
                        .join(manifest_rel)
                        .symlink_metadata()
                        .is_ok()
                    {
                        tracing::warn!(
                            "shell extension: skipping {} (invalid or escaping extension.json)",
                            canonical_ext_dir.display()
                        );
                    }
                    continue;
                }
            };

            let manifest_len = std::fs::metadata(&manifest_path)
                .map(|m| m.len())
                .unwrap_or(u64::MAX);
            if manifest_len > MAX_MANIFEST_BYTES {
                tracing::warn!(
                    "shell extension: skipping {} (extension.json exceeds {} bytes)",
                    canonical_ext_dir.display(),
                    MAX_MANIFEST_BYTES
                );
                continue;
            }

            let text = match std::fs::read_to_string(&manifest_path) {
                Ok(text) => text,
                Err(e) => {
                    tracing::warn!(
                        "shell extension: skipping {} (cannot read extension.json: {e})",
                        canonical_ext_dir.display()
                    );
                    continue;
                }
            };

            let manifest: Manifest = match serde_json::from_str(&text) {
                Ok(manifest) => manifest,
                Err(e) => {
                    tracing::warn!(
                        "shell extension: skipping {} (invalid extension.json: {e})",
                        canonical_ext_dir.display()
                    );
                    continue;
                }
            };

            if !valid_id(&manifest.id) {
                tracing::warn!(
                    "shell extension: skipping {} (invalid id {:?})",
                    canonical_ext_dir.display(),
                    manifest.id
                );
                continue;
            }

            // Precedence: disable > enable > manifest.enabled (default true).
            if policy.disable.iter().any(|id| id == &manifest.id) {
                continue;
            }
            let active = policy.enable.iter().any(|id| id == &manifest.id) || manifest.enabled;
            if !active {
                continue;
            }

            if !seen_ids.insert(manifest.id.clone()) {
                tracing::warn!(
                    "shell extension: duplicate id {:?} in {}; keeping earlier definition",
                    manifest.id,
                    canonical_ext_dir.display()
                );
                continue;
            }

            let script_path = match verify_asset_path(&canonical_ext_dir, &manifest.script) {
                Ok(path) => path,
                Err(e) => {
                    tracing::warn!("shell extension {:?}: invalid script: {e}", manifest.id);
                    continue;
                }
            };

            let style_path = match manifest.style.as_deref().map(str::trim) {
                Some("") | None => None,
                Some(style_rel) => match verify_asset_path(&canonical_ext_dir, style_rel) {
                    Ok(path) => Some(path),
                    Err(e) => {
                        tracing::warn!("shell extension {:?}: invalid style: {e}", manifest.id);
                        continue;
                    }
                },
            };

            let mut hasher = Fnv64::new();
            hasher.write_file(&manifest_path);
            hasher.write_file(&script_path);
            if let Some(style) = &style_path {
                hasher.write_file(style);
            }
            let mut revision = hasher.finish_hex();
            if force_gen > 0 && (force_id.is_none() || force_id == Some(manifest.id.as_str())) {
                revision.push('-');
                revision.push_str(&force_gen.to_string());
            }

            let script = asset_file_url(&script_path, &revision);
            let style = style_path
                .as_deref()
                .map(|path| asset_file_url(path, &revision));
            let name = manifest
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&manifest.id)
                .to_owned();

            found.push(ShellExtension {
                id: manifest.id,
                name,
                slot: manifest.slot,
                script,
                style,
                revision,
                version: manifest.version,
                description: manifest.description,
                options: manifest.options,
            });
        }
    }

    found.sort_by(|a, b| a.id.cmp(&b.id));
    found
}

/// Compute `(changed, removed)` extension IDs between two sorted snapshots.
pub fn diff(previous: &[ShellExtension], next: &[ShellExtension]) -> (Vec<String>, Vec<String>) {
    let prev_map: HashMap<&str, &ShellExtension> =
        previous.iter().map(|ext| (ext.id.as_str(), ext)).collect();
    let next_map: HashMap<&str, &ShellExtension> =
        next.iter().map(|ext| (ext.id.as_str(), ext)).collect();

    let mut changed: Vec<String> = next
        .iter()
        .filter(|ext| prev_map.get(ext.id.as_str()).copied() != Some(*ext))
        .map(|ext| ext.id.clone())
        .collect();
    changed.sort();

    let mut removed: Vec<String> = previous
        .iter()
        .filter(|ext| !next_map.contains_key(ext.id.as_str()))
        .map(|ext| ext.id.clone())
        .collect();
    removed.sort();

    (changed, removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "viewport-ext-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn discovers_valid_extension_with_script_style_and_options() {
        let root = temp_root("valid");
        let ext = root.join("workspace-pill");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::write(
            ext.join("extension.json"),
            r#"{
              "id": "workspace-pill",
              "name": "Workspace Pill",
              "version": "1.0.0",
              "description": "Test pill",
              "slot": "bar-center",
              "script": "index.js",
              "style": "style.css",
              "options": { "prefix": "WS" }
            }"#,
        )
        .unwrap();
        std::fs::write(ext.join("index.js"), "console.log('hi');").unwrap();
        std::fs::write(ext.join("style.css"), ".pill { color: red; }").unwrap();

        let list = discover(std::slice::from_ref(&root), &Policy::default(), 0, None);
        assert_eq!(list.len(), 1);
        let item = &list[0];
        assert_eq!(item.id, "workspace-pill");
        assert_eq!(item.name, "Workspace Pill");
        assert_eq!(item.slot, ExtensionSlot::BarCenter);
        assert!(item.script.starts_with("file://"));
        assert!(item.script.contains("index.js?v="));
        assert!(item.style.as_deref().unwrap().contains("style.css?v="));
        assert_eq!(item.version.as_deref(), Some("1.0.0"));
        assert_eq!(item.options, Some(serde_json::json!({ "prefix": "WS" })));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn blocks_path_traversal_remote_urls_and_escaping_symlinks() {
        let root = temp_root("security");
        let outside = root.join("secret.js");
        std::fs::write(&outside, "secret").unwrap();
        let exts_root = root.join("extensions");
        std::fs::create_dir_all(&exts_root).unwrap();

        // 1. ../ traversal
        let ext_dotdot = exts_root.join("dotdot");
        std::fs::create_dir_all(&ext_dotdot).unwrap();
        std::fs::write(
            ext_dotdot.join("extension.json"),
            r#"{"id":"dotdot","slot":"bar-right","script":"../../secret.js"}"#,
        )
        .unwrap();

        // 2. absolute path
        let ext_abs = exts_root.join("abs");
        std::fs::create_dir_all(&ext_abs).unwrap();
        std::fs::write(
            ext_abs.join("extension.json"),
            format!(
                r#"{{"id":"abs","slot":"bar-right","script":"{}"}}"#,
                outside.display()
            ),
        )
        .unwrap();

        // 3. remote URL
        let ext_url = exts_root.join("remote");
        std::fs::create_dir_all(&ext_url).unwrap();
        std::fs::write(
            ext_url.join("extension.json"),
            r#"{"id":"remote","slot":"bar-right","script":"https://evil.example/a.js"}"#,
        )
        .unwrap();

        // 4. symlink inside extension dir pointing outside
        let ext_sym = exts_root.join("sym");
        std::fs::create_dir_all(&ext_sym).unwrap();
        symlink(&outside, ext_sym.join("escape.js")).unwrap();
        std::fs::write(
            ext_sym.join("extension.json"),
            r#"{"id":"sym","slot":"bar-right","script":"escape.js"}"#,
        )
        .unwrap();

        // 5. escaping style symlink
        let ext_style_sym = exts_root.join("stylesym");
        std::fs::create_dir_all(&ext_style_sym).unwrap();
        std::fs::write(ext_style_sym.join("ok.js"), "// ok").unwrap();
        symlink(&outside, ext_style_sym.join("escape.css")).unwrap();
        std::fs::write(
            ext_style_sym.join("extension.json"),
            r#"{"id":"stylesym","slot":"desktop","script":"ok.js","style":"escape.css"}"#,
        )
        .unwrap();

        // 6. directory symlink escaping extensions root
        let outside_ext = root.join("outside-ext");
        std::fs::create_dir_all(&outside_ext).unwrap();
        std::fs::write(outside_ext.join("ok.js"), "// ok").unwrap();
        std::fs::write(
            outside_ext.join("extension.json"),
            r#"{"id":"escaped-dir","slot":"overlay","script":"ok.js"}"#,
        )
        .unwrap();
        symlink(&outside_ext, exts_root.join("escaped-dir")).unwrap();

        let list = discover(
            std::slice::from_ref(&exts_root),
            &Policy::default(),
            0,
            None,
        );
        assert!(
            list.is_empty(),
            "all traversal and symlink escapes must be rejected, got {list:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn policy_enable_disable_and_master_switch_precedence() {
        let root = temp_root("policy");
        for (id, enabled) in [("alpha", true), ("beta", false), ("gamma", true)] {
            let dir = root.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("index.js"), "// js").unwrap();
            std::fs::write(
                dir.join("extension.json"),
                format!(
                    r#"{{"id":"{id}","slot":"bar-left","script":"index.js","enabled":{enabled}}}"#
                ),
            )
            .unwrap();
        }

        // Default: alpha + gamma
        let ids = |policy: &Policy| -> Vec<String> {
            discover(std::slice::from_ref(&root), policy, 0, None)
                .into_iter()
                .map(|e| e.id)
                .collect()
        };
        assert_eq!(ids(&Policy::default()), vec!["alpha", "gamma"]);

        // Master disabled: empty
        assert!(ids(&Policy {
            enabled: false,
            ..Default::default()
        })
        .is_empty());

        // enable overrides manifest enabled:false; disable wins over enable
        assert_eq!(
            ids(&Policy {
                enabled: true,
                enable: vec!["beta".into(), "alpha".into()],
                disable: vec!["alpha".into()],
            }),
            vec!["beta", "gamma"]
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn revision_changes_on_edit_and_diff_isolates_changed_and_removed() {
        let root = temp_root("diff");
        for id in ["one", "two"] {
            let dir = root.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("index.js"), format!("// {id} v1")).unwrap();
            std::fs::write(
                dir.join("extension.json"),
                format!(r#"{{"id":"{id}","slot":"bar-center","script":"index.js"}}"#),
            )
            .unwrap();
        }

        let first = discover(std::slice::from_ref(&root), &Policy::default(), 0, None);
        assert_eq!(first.len(), 2);

        // Edit only "one" and remove "two"
        std::fs::write(root.join("one/index.js"), "// one v2").unwrap();
        std::fs::remove_dir_all(root.join("two")).unwrap();

        let second = discover(std::slice::from_ref(&root), &Policy::default(), 0, None);
        let (changed, removed) = diff(&first, &second);
        assert_eq!(changed, vec!["one"]);
        assert_eq!(removed, vec!["two"]);
        assert_ne!(first[0].revision, second[0].revision);

        // Force reload bumps revision even without file edits
        let forced = discover(
            std::slice::from_ref(&root),
            &Policy::default(),
            1,
            Some("one"),
        );
        let (changed_forced, removed_forced) = diff(&second, &forced);
        assert_eq!(changed_forced, vec!["one"]);
        assert!(removed_forced.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Write a manifest whose serialized size is exactly `total` bytes by
    /// padding the JSON document with trailing spaces (valid JSON whitespace).
    fn padded_manifest(id: &str, total: usize) -> String {
        let mut text = format!(r#"{{"id":"{id}","slot":"bar-left","script":"index.js"}}"#);
        assert!(text.len() <= total, "base manifest already exceeds {total}");
        text.push_str(&" ".repeat(total - text.len()));
        assert_eq!(text.len(), total);
        text
    }

    /// Force `path`'s mtime back to `modified` so a content rewrite keeps an
    /// identical `(len, mtime)` metadata signature.
    fn restore_mtime(path: &Path, modified: std::time::SystemTime) {
        let file = std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open for set_times");
        file.set_times(std::fs::FileTimes::new().set_modified(modified))
            .expect("set_times");
    }

    fn discovered_ids(root: &Path, policy: &Policy) -> Vec<String> {
        discover(std::slice::from_ref(&root.to_path_buf()), policy, 0, None)
            .into_iter()
            .map(|ext| ext.id)
            .collect()
    }

    #[test]
    fn rejects_invalid_ids() {
        for bad in [
            "", ".", "..", "../a", "a/b", "bad name", "-leading", "_lead",
        ] {
            assert!(!valid_id(bad), "should reject {bad:?}");
        }
        for ok in ["a", "hello-world", "clock_2", "Ext123"] {
            assert!(valid_id(ok), "should accept {ok:?}");
        }
    }

    #[test]
    fn extensions_asset_paths_reject_traversal_absolute_and_escaping_symlinks() {
        let root = temp_root("containment");
        let ext = root.join("ext");
        std::fs::create_dir_all(ext.join("sub")).unwrap();
        std::fs::write(ext.join("index.js"), "// ok").unwrap();
        std::fs::write(ext.join("sub/app.js"), "// ok").unwrap();

        let outside_file = root.join("outside.js");
        std::fs::write(&outside_file, "// outside").unwrap();
        let outside_dir = root.join("outside-dir");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("x.js"), "// outside").unwrap();
        // Symlink to a file outside, to a directory outside, and a `..`-relative
        // symlink that resolves back above the extension directory.
        symlink(&outside_file, ext.join("escape.js")).unwrap();
        symlink(&outside_dir, ext.join("escape-dir")).unwrap();
        symlink(ext.join(".."), ext.join("up")).unwrap();
        // In-tree symlink: allowed, it never leaves the extension directory.
        symlink(ext.join("sub"), ext.join("inner-link")).unwrap();

        let canonical_ext = std::fs::canonicalize(&ext).unwrap();

        for ok in ["index.js", "./index.js", "sub/app.js", "inner-link/app.js"] {
            let resolved = verify_asset_path(&canonical_ext, ok)
                .unwrap_or_else(|e| panic!("{ok:?} should be contained: {e}"));
            assert!(
                resolved.starts_with(&canonical_ext),
                "{ok:?} resolved outside the extension dir: {}",
                resolved.display()
            );
            assert!(resolved.is_file(), "{ok:?} must resolve to a regular file");
        }

        let absolutely_outside = outside_file.display().to_string();
        let cases = [
            "",
            "   ",
            "index.js\0more",
            "../outside.js",
            "../../outside.js",
            "sub/../../outside.js",
            "sub/../index.js",
            "/etc/passwd",
            absolutely_outside.as_str(),
            "https://evil.example/a.js",
            "file:///etc/passwd",
            "missing.js",
            "sub",
            "escape.js",
            "escape-dir",
            "escape-dir/x.js",
            "up/outside.js",
            "up/outside-dir/x.js",
        ];
        for rel in cases {
            assert!(
                verify_asset_path(&canonical_ext, rel).is_err(),
                "{rel:?} must be rejected by path containment"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn extensions_discovery_rejects_escaping_manifest_and_non_regular_assets() {
        let root = temp_root("discover-containment");
        let exts_root = root.join("extensions");
        std::fs::create_dir_all(&exts_root).unwrap();

        // Manifest itself is a symlink escaping the extension directory.
        let outside_manifest = root.join("outside.json");
        std::fs::write(
            &outside_manifest,
            r#"{"id":"manifest-escape","slot":"bar-left","script":"index.js"}"#,
        )
        .unwrap();
        let escaped = exts_root.join("manifest-escape");
        std::fs::create_dir_all(&escaped).unwrap();
        std::fs::write(escaped.join("index.js"), "// js").unwrap();
        symlink(&outside_manifest, escaped.join("extension.json")).unwrap();

        // Script names a directory rather than a regular file.
        let dir_script = exts_root.join("dir-script");
        std::fs::create_dir_all(dir_script.join("assets")).unwrap();
        std::fs::write(
            dir_script.join("extension.json"),
            r#"{"id":"dir-script","slot":"bar-left","script":"assets"}"#,
        )
        .unwrap();

        // Style names a directory rather than a regular file.
        let dir_style = exts_root.join("dir-style");
        std::fs::create_dir_all(dir_style.join("theme")).unwrap();
        std::fs::write(dir_style.join("index.js"), "// js").unwrap();
        std::fs::write(
            dir_style.join("extension.json"),
            r#"{"id":"dir-style","slot":"desktop","script":"index.js","style":"theme"}"#,
        )
        .unwrap();

        // In-tree symlinks are fine: containment, not symmetry, is the rule.
        let ok = exts_root.join("contained-link");
        std::fs::create_dir_all(ok.join("real")).unwrap();
        std::fs::write(ok.join("real/app.js"), "// js").unwrap();
        symlink(ok.join("real"), ok.join("link")).unwrap();
        std::fs::write(
            ok.join("extension.json"),
            r#"{"id":"contained-link","slot":"overlay","script":"link/app.js"}"#,
        )
        .unwrap();

        assert_eq!(
            discovered_ids(&exts_root, &Policy::default()),
            vec!["contained-link".to_string()],
            "escaping manifest and non-regular assets must be skipped"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn extensions_manifest_size_limit_refuses_oversized_manifests() {
        let root = temp_root("manifest-size");
        // At the limit (inclusive) and well under it are both accepted; one byte
        // over the limit is refused without ever being read as JSON.
        for (id, size) in [
            ("under-limit", 200 * 1024),
            ("at-limit", MAX_MANIFEST_BYTES as usize),
            ("over-limit", MAX_MANIFEST_BYTES as usize + 1),
        ] {
            let dir = root.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("index.js"), "// js").unwrap();
            std::fs::write(dir.join("extension.json"), padded_manifest(id, size)).unwrap();
            assert_eq!(
                std::fs::metadata(dir.join("extension.json")).unwrap().len(),
                size as u64
            );
        }

        assert_eq!(
            discovered_ids(&root, &Policy::default()),
            vec!["at-limit".to_string(), "under-limit".to_string()],
            "only manifests of at most {MAX_MANIFEST_BYTES} bytes may load"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn extensions_oversized_assets_fall_back_to_metadata_fingerprint() {
        let root = temp_root("fingerprint");
        let small = root.join("small");
        let large = root.join("large");
        let oversize_len = MAX_HASH_BYTES as usize + 1;
        for (dir, id) in [(&small, "small"), (&large, "large")] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(
                dir.join("extension.json"),
                format!(r#"{{"id":"{id}","slot":"bar-left","script":"index.js"}}"#),
            )
            .unwrap();
        }
        std::fs::write(small.join("index.js"), "a".repeat(4096)).unwrap();
        std::fs::write(large.join("index.js"), "a".repeat(oversize_len)).unwrap();

        let revision = |id: &str| -> String {
            discover(std::slice::from_ref(&root), &Policy::default(), 0, None)
                .into_iter()
                .find(|ext| ext.id == id)
                .unwrap_or_else(|| panic!("{id} must be discovered"))
                .revision
        };

        let small_before = revision("small");
        let large_before = revision("large");

        // Rewrite identical-length content and restore the mtime, so the only
        // observable difference is the bytes on disk.
        for dir in [&small, &large] {
            let asset = dir.join("index.js");
            let meta = std::fs::metadata(&asset).unwrap();
            let (len, modified) = (meta.len(), meta.modified().unwrap());
            std::fs::write(&asset, "b".repeat(len as usize)).unwrap();
            restore_mtime(&asset, modified);
            let after = std::fs::metadata(&asset).unwrap();
            assert_eq!(after.len(), len, "rewrite must keep the asset length");
            assert_eq!(
                after.modified().unwrap(),
                modified,
                "rewrite must keep the asset mtime"
            );
        }

        assert_ne!(
            revision("small"),
            small_before,
            "assets up to {MAX_HASH_BYTES} bytes must be content-hashed"
        );
        assert_eq!(
            revision("large"),
            large_before,
            "assets over {MAX_HASH_BYTES} bytes must only fingerprint (len, mtime)"
        );

        // Length is still part of the metadata fingerprint.
        let asset = large.join("index.js");
        let mut grown = std::fs::read(&asset).unwrap();
        grown.push(b'!');
        std::fs::write(&asset, &grown).unwrap();
        assert_ne!(
            revision("large"),
            large_before,
            "a length change must bump the metadata fingerprint"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn extensions_policy_precedence_disable_beats_enable_beats_manifest() {
        let root = temp_root("policy-precedence");
        for (id, enabled) in [("on", true), ("off", false)] {
            let dir = root.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("index.js"), "// js").unwrap();
            std::fs::write(
                dir.join("extension.json"),
                format!(
                    r#"{{"id":"{id}","slot":"bar-left","script":"index.js","enabled":{enabled}}}"#
                ),
            )
            .unwrap();
        }

        // The manifest's own `enabled` flag decides when no policy mentions it.
        assert_eq!(
            discovered_ids(&root, &Policy::default()),
            vec!["on".to_string()]
        );

        // `enable` overrides `"enabled": false`.
        let enable_off = Policy {
            enable: vec!["off".into()],
            ..Default::default()
        };
        assert_eq!(
            discovered_ids(&root, &enable_off),
            vec!["off".to_string(), "on".to_string()]
        );

        // `disable` overrides `"enabled": true`.
        let disable_on = Policy {
            disable: vec!["on".into()],
            ..Default::default()
        };
        assert!(discovered_ids(&root, &disable_on).is_empty());

        // `disable` wins over `enable` for the same id, whichever way the
        // manifest leans: only the id left over by its manifest flag survives.
        for (id, expected) in [("off", "on"), ("on", "")] {
            let both = Policy {
                enable: vec![id.into()],
                disable: vec![id.into()],
                ..Default::default()
            };
            let expected: Vec<String> = if expected.is_empty() {
                Vec::new()
            } else {
                vec![expected.to_string()]
            };
            assert_eq!(
                discovered_ids(&root, &both),
                expected,
                "disable must win over enable for {id:?}"
            );
        }

        // The master switch outranks both lists.
        let master_off = Policy {
            enabled: false,
            enable: vec!["off".into(), "on".into()],
            disable: vec!["off".into()],
        };
        assert!(discovered_ids(&root, &master_off).is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Re-scanning the same unchanged extension root must reuse its child
    /// listing — and must not canonicalise every plain child directory again.
    /// Hashing an edited asset is still done per scan so hot reload sees the
    /// new revision, and adding or removing a root child invalidates the list.
    #[test]
    fn unchanged_roots_reuse_the_directory_listing_but_still_rehash_assets() {
        let root = temp_root("scan-cache");
        let make_ext = |id: &str| {
            let dir = root.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("index.js"), format!("// {id} v1")).unwrap();
            std::fs::write(
                dir.join("extension.json"),
                format!(r#"{{"id":"{id}","slot":"bar-center","script":"index.js"}}"#),
            )
            .unwrap();
        };
        make_ext("one");

        let mut cache = ScanCache::default();
        let first = discover_with_cache(
            &mut cache,
            std::slice::from_ref(&root),
            &Policy::default(),
            0,
            None,
        );
        assert_eq!(
            first.iter().map(|ext| ext.id.as_str()).collect::<Vec<_>>(),
            vec!["one"]
        );
        assert_eq!(cache.read_dirs, 1);
        assert_eq!(
            cache.child_canonicalizes, 0,
            "a plain child directory needs no canonicalize walk"
        );

        let second = discover_with_cache(
            &mut cache,
            std::slice::from_ref(&root),
            &Policy::default(),
            0,
            None,
        );
        assert_eq!(second, first);
        assert_eq!(
            cache.read_dirs, 1,
            "an unchanged root must not be read_dir'd again"
        );

        // Editing an asset changes the revision without changing the root's
        // own listing, so the cached children are reused and the bytes are
        // hashed again.
        std::fs::write(root.join("one/index.js"), "// one v2 edited").unwrap();
        let edited = discover_with_cache(
            &mut cache,
            std::slice::from_ref(&root),
            &Policy::default(),
            0,
            None,
        );
        assert_ne!(
            edited[0].revision, first[0].revision,
            "an edited asset still changes its revision"
        );
        assert_eq!(
            cache.read_dirs, 1,
            "an in-place edit leaves the root list valid"
        );

        // A new child directory changes the root's metadata and rescans it.
        make_ext("two");
        let bump = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        let _ = std::fs::File::open(&root)
            .and_then(|dir| dir.set_times(std::fs::FileTimes::new().set_modified(bump)));
        let added = discover_with_cache(
            &mut cache,
            std::slice::from_ref(&root),
            &Policy::default(),
            0,
            None,
        );
        assert_eq!(
            added.iter().map(|ext| ext.id.as_str()).collect::<Vec<_>>(),
            vec!["one", "two"]
        );
        assert_eq!(cache.read_dirs, 2, "a changed root is read_dir'd again");

        // A symlink child still goes through canonicalize for containment and
        // an escaping one is skipped on every scan.
        let outside = temp_root("scan-cache-outside");
        symlink(&outside, root.join("escape")).unwrap();
        let bump = std::time::SystemTime::now() + std::time::Duration::from_secs(10);
        let _ = std::fs::File::open(&root)
            .and_then(|dir| dir.set_times(std::fs::FileTimes::new().set_modified(bump)));
        let with_escape = discover_with_cache(
            &mut cache,
            std::slice::from_ref(&root),
            &Policy::default(),
            0,
            None,
        );
        assert_eq!(
            with_escape
                .iter()
                .map(|ext| ext.id.as_str())
                .collect::<Vec<_>>(),
            vec!["one", "two"],
            "an escaping directory symlink must still be rejected"
        );
        assert_eq!(cache.read_dirs, 3);
        assert_eq!(
            cache.child_canonicalizes, 1,
            "only a symlink child is canonicalized"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
