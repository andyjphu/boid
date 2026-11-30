use super::{Skill, Skills, bundled, parser};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Clone, PartialEq)]
pub struct Snapshot {
    pub skills: Skills,
    pub warnings: Vec<String>,
    pub budget: usize,
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    catalog_characters: Option<usize>,
    #[serde(default)]
    rules: Vec<Rule>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    id: Option<String>,
    name: Option<String>,
    enabled: Option<bool>,
    allow_implicit_invocation: Option<bool>,
}
#[derive(Default, Deserialize)]
struct Metadata {
    #[serde(default)]
    policy: Policy,
    dependencies: Option<serde_yaml::Value>,
}
#[derive(Default, Deserialize)]
struct Policy {
    allow_implicit_invocation: Option<bool>,
    #[serde(default)]
    products: Vec<String>,
}

#[derive(Default)]
struct KbIgnore {
    kb: Option<PathBuf>,
    directories: Vec<PathBuf>,
}
impl KbIgnore {
    fn load(root: &Path) -> Result<Self> {
        let Some(parent) = root.parent() else {
            return Ok(Self::default());
        };
        let file = parent.join(".kbignore");
        if !file.exists() {
            return Ok(Self::default());
        }
        let kb = parent.canonicalize()?;
        let text = read_text(&file)?;
        let mut directories = vec![];
        for (index, line) in text.lines().enumerate() {
            let rule = line.trim();
            if rule.is_empty() || rule.starts_with('#') {
                continue;
            }
            let without_leading = rule.strip_prefix('/').unwrap_or(rule);
            let relative = without_leading.strip_suffix('/').unwrap_or(without_leading);
            if !rule.ends_with('/')
                || relative.split('/').any(|part| {
                    part.is_empty()
                        || matches!(part, "." | "..")
                        || part.chars().any(|ch| matches!(ch, '*' | '?' | '\\'))
                })
            {
                bail!(
                    "{}:{}: expected a literal KB-relative directory ending in /",
                    file.display(),
                    index + 1
                );
            }
            directories.push(kb.join(relative));
        }
        Ok(Self {
            kb: Some(kb),
            directories,
        })
    }
    fn excluded(&self, path: &Path) -> bool {
        self.directories
            .iter()
            .any(|directory| path.starts_with(directory))
    }
    fn outside(&self, path: &Path) -> bool {
        self.kb.as_ref().is_some_and(|kb| !path.starts_with(kb))
    }
}

// Runtime packages belong to this Boid instance, never to another harness's
// global or repository skill roots. None is used by in-memory test hubs.
pub fn roots(root: Option<&Path>) -> Vec<PathBuf> {
    root.into_iter().map(Path::to_path_buf).collect()
}

pub fn scan(cwd: &Path, root: Option<&Path>) -> Snapshot {
    scan_roots(&roots(root), &cwd.join(".boid/skills.json"))
}

pub fn scan_cancellable(
    cwd: &Path,
    root: Option<&Path>,
    cancelled: &AtomicBool,
) -> Option<Snapshot> {
    if cancelled.load(Ordering::Acquire) {
        return None;
    }
    let snapshot = scan_inner(&roots(root), &cwd.join(".boid/skills.json"), cancelled);
    (!cancelled.load(Ordering::Acquire)).then_some(snapshot)
}

pub fn scan_roots(roots: &[PathBuf], config_path: &Path) -> Snapshot {
    scan_inner(roots, config_path, &AtomicBool::new(false))
}

fn scan_inner(roots: &[PathBuf], config_path: &Path, cancelled: &AtomicBool) -> Snapshot {
    let mut snapshot = Snapshot {
        skills: bundled(),
        warnings: vec![],
        budget: 8000,
    };
    let config = match read_text(config_path) {
        Ok(text) => serde_json::from_str::<Config>(&text).map_err(anyhow::Error::from),
        Err(error)
            if !config_path.exists()
                && error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(Config::default())
        }
        Err(error) => Err(error),
    };
    let config = match config {
        Ok(config) => config,
        Err(error) => {
            // A broken disable rule must not accidentally enable skills.
            snapshot.skills.clear();
            snapshot.warnings.push(format!(
                "{}: {error}. Skills unavailable until configuration is repaired.",
                config_path.display()
            ));
            return snapshot;
        }
    };
    snapshot.budget = config.catalog_characters.unwrap_or(8000).min(40000);
    let mut visited = BTreeSet::new();
    let mut paths = BTreeSet::new();
    for root in roots {
        let ignore = match KbIgnore::load(root) {
            Ok(ignore) => ignore,
            Err(error) => {
                snapshot.warnings.push(format!(
                    "Invalid .kbignore; KB skills were not scanned: {error}"
                ));
                continue;
            }
        };
        walk(
            root,
            0,
            &ignore,
            &mut visited,
            &mut paths,
            &mut snapshot.warnings,
            cancelled,
        );
    }
    for path in paths {
        if cancelled.load(Ordering::Acquire) {
            return snapshot;
        }
        match load(&path) {
            Ok(skill) => {
                snapshot
                    .skills
                    .insert(path.to_string_lossy().into_owned(), skill);
            }
            Err(error) => snapshot
                .warnings
                .push(format!("{}: {error}", path.display())),
        }
    }
    for rule in config.rules {
        if rule.id.is_none() == rule.name.is_none() {
            snapshot.skills.clear();
            snapshot.warnings.push("Each skill rule must specify exactly one id or name. Skills unavailable until configuration is repaired.".into());
            break;
        }
        for (id, skill) in snapshot.skills.iter_mut() {
            if rule.id.as_ref() == Some(id) || rule.name.as_ref() == Some(&skill.name) {
                if let Some(enabled) = rule.enabled {
                    skill.enabled = enabled;
                }
                if let Some(implicit) = rule.allow_implicit_invocation {
                    skill.implicit = implicit;
                }
            }
        }
    }
    snapshot
}

fn walk(
    path: &Path,
    depth: usize,
    ignore: &KbIgnore,
    visited: &mut BTreeSet<PathBuf>,
    files: &mut BTreeSet<PathBuf>,
    warnings: &mut Vec<String>,
    cancelled: &AtomicBool,
) {
    if cancelled.load(Ordering::Acquire) || ignore.excluded(path) {
        return;
    }
    let canonical = match path.canonicalize() {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && depth == 0 => return,
        Err(e) => {
            warnings.push(format!("{}: {e}", path.display()));
            return;
        }
    };
    if ignore.excluded(&canonical) {
        return;
    }
    if ignore.outside(&canonical) {
        warnings.push(format!(
            "{}: skill directory resolves outside the KB",
            path.display()
        ));
        return;
    }
    if visited.contains(&canonical) {
        return;
    }
    if depth > 8 || visited.len() >= 1024 || files.len() >= 256 {
        warnings.push(format!(
            "Skill discovery limit reached at {} (8 levels, 1024 directories, 256 packages).",
            path.display()
        ));
        return;
    }
    visited.insert(canonical.clone());
    let skill = canonical.join("SKILL.md");
    if skill.exists() {
        match skill.canonicalize() {
            Ok(p) if ignore.excluded(&p) => (),
            Ok(p) if ignore.outside(&p) => warnings.push(format!(
                "{}: skill file resolves outside the KB",
                skill.display()
            )),
            Ok(p) => {
                files.insert(p);
            }
            Err(e) => warnings.push(format!("{}: {e}", skill.display())),
        }
        return;
    }
    match fs::read_dir(&canonical) {
        Ok(entries) => {
            let mut directories = vec![];
            for entry in entries {
                if cancelled.load(Ordering::Acquire) {
                    return;
                }
                match entry {
                    Ok(entry) if entry.path().is_dir() => directories.push(entry.path()),
                    Ok(_) => (),
                    Err(e) => warnings.push(format!("{}: {e}", canonical.display())),
                }
            }
            directories.sort();
            for directory in directories {
                walk(
                    &directory,
                    depth + 1,
                    ignore,
                    visited,
                    files,
                    warnings,
                    cancelled,
                );
            }
        }
        Err(e) => warnings.push(format!("{}: {e}", canonical.display())),
    }
}

fn read_text(path: &Path) -> Result<String> {
    // Check before opening so a FIFO cannot stall the session boundary.
    if !fs::metadata(path)?.is_file() {
        bail!("Expected a regular file");
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(512 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 512 * 1024 {
        bail!("File exceeds 512 KiB");
    }
    Ok(String::from_utf8(bytes)?)
}

fn load(path: &Path) -> Result<Skill> {
    let text = read_text(path)?;
    let directory = path.parent().context("Skill has no parent directory")?;
    let parsed = parser::parse_skill_frontmatter_metadata(&text, || {
        directory
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    })?;
    let metadata_path = directory.join("agents/openai.yaml");
    let metadata: Metadata = if metadata_path.exists() {
        serde_yaml::from_str(&read_text(&metadata_path)?)?
    } else {
        Metadata::default()
    };
    let mut warnings = vec![];
    if metadata.dependencies.is_some() {
        warnings.push("Declared dependencies are not provisioned by Boid. Inspect agents/openai.yaml and verify tools before use.".into());
    }
    if !metadata.policy.products.is_empty() {
        warnings.push(
            "Product restrictions in agents/openai.yaml are unsupported; this skill is disabled."
                .into(),
        );
    }
    Ok(Skill {
        name: parsed.name,
        description: parsed.description,
        version: "local file".into(),
        source: path.to_string_lossy().into_owned(),
        text,
        directory: Some(directory.to_string_lossy().into_owned()),
        enabled: metadata.policy.products.is_empty(),
        implicit: metadata.policy.allow_implicit_invocation.unwrap_or(true),
        warnings,
    })
}

/// Metadata-only detection uses discovery's traversal bounds and package boundaries.
#[derive(PartialEq)]
pub(super) struct Fingerprint(Vec<(PathBuf, Option<FileStamp>)>);
#[derive(PartialEq)]
struct FileStamp {
    length: u64,
    modified: Option<std::time::SystemTime>,
    directory: bool,
    #[cfg(unix)]
    unix: (u64, i64, i64, u32),
}
pub(super) fn fingerprint(
    cwd: &Path,
    root: Option<&Path>,
    cancelled: &AtomicBool,
) -> Option<Fingerprint> {
    let roots = roots(root);
    let mut visited = BTreeSet::new();
    let mut files = BTreeSet::new();
    let mut ignore_files = vec![];
    for root in &roots {
        if let Some(parent) = root.parent() {
            ignore_files.push(parent.join(".kbignore"));
        }
        if let Ok(ignore) = KbIgnore::load(root) {
            walk(
                root,
                0,
                &ignore,
                &mut visited,
                &mut files,
                &mut vec![],
                cancelled,
            );
        }
    }
    let mut paths = visited;
    paths.extend(roots);
    paths.extend(ignore_files);
    paths.insert(cwd.join(".boid/skills.json"));
    for file in files {
        paths.insert(file.parent()?.join("agents/openai.yaml"));
        paths.insert(file);
    }
    let mut stamps = Vec::with_capacity(paths.len());
    for path in paths {
        if cancelled.load(Ordering::Acquire) {
            return None;
        }
        let stamp = fs::metadata(&path).ok().map(|meta| {
            #[cfg(unix)]
            use std::os::unix::fs::MetadataExt;
            FileStamp {
                length: meta.len(),
                modified: meta.modified().ok(),
                directory: meta.is_dir(),
                #[cfg(unix)]
                unix: (meta.ino(), meta.ctime(), meta.ctime_nsec(), meta.mode()),
            }
        });
        stamps.push((path, stamp));
    }
    Some(Fingerprint(stamps))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kb_ignore_prunes_directories_and_symlink_aliases() {
        use std::os::unix::fs::symlink;
        let work = tempfile::tempdir().unwrap();
        let kb = work.path().join("kb");
        let root = kb.join("skills");
        let active = root.join("core/active");
        let old = kb.join("is-old/archived");
        let outside = work.path().join("outside");
        for (path, name) in [
            (&active, "active"),
            (&old, "archived"),
            (&outside, "outside"),
        ] {
            fs::create_dir_all(path).unwrap();
            fs::write(
                path.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: test\n---\nbody\n"),
            )
            .unwrap();
        }
        fs::create_dir_all(root.join("file-alias")).unwrap();
        symlink(&old, root.join("old-alias")).unwrap();
        symlink(&outside, root.join("external-alias")).unwrap();
        symlink(old.join("SKILL.md"), root.join("file-alias/SKILL.md")).unwrap();
        fs::write(kb.join(".kbignore"), "# Retired material\nis-old/\n").unwrap();
        let snapshot = scan(work.path(), Some(&root));
        let names: Vec<_> = snapshot.skills.values().map(|s| s.name.as_str()).collect();
        assert_eq!(names.len(), 2); // active plus the compiled-in Humanizer
        assert!(names.contains(&"active") && names.contains(&"humanizer"));
        assert!(
            snapshot
                .warnings
                .iter()
                .any(|warning| warning.contains("outside the KB"))
        );
    }

    #[test]
    fn kb_ignore_edit_changes_fingerprint_and_invalid_rules_fail_closed() {
        let work = tempfile::tempdir().unwrap();
        let kb = work.path().join("kb");
        let root = kb.join("skills");
        let hidden = root.join("hidden");
        fs::create_dir_all(&hidden).unwrap();
        fs::write(
            hidden.join("SKILL.md"),
            "---\nname: hidden\ndescription: test\n---\nbody\n",
        )
        .unwrap();
        let rules = kb.join(".kbignore");
        fs::write(&rules, "skills/hidden/\n").unwrap();
        let before = fingerprint(work.path(), Some(&root), &AtomicBool::new(false)).unwrap();
        assert!(
            !scan(work.path(), Some(&root))
                .skills
                .values()
                .any(|s| s.name == "hidden")
        );
        fs::write(&rules, "# No directories ignored\n").unwrap();
        let after = fingerprint(work.path(), Some(&root), &AtomicBool::new(false)).unwrap();
        assert!(before != after);
        assert!(
            scan(work.path(), Some(&root))
                .skills
                .values()
                .any(|s| s.name == "hidden")
        );
        for rule in ["../outside/\n", "is-old//\n", "is-old/./\n"] {
            fs::write(&rules, rule).unwrap();
            let invalid = scan(work.path(), Some(&root));
            assert!(!invalid.skills.values().any(|s| s.name == "hidden"));
            assert!(
                invalid
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("Invalid .kbignore"))
            );
        }
    }

    #[test]
    fn only_boid_root_is_discovered_and_supporting_files_stay_with_package() {
        let work = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let root = state.path().join("skills");
        for (directory, name) in [
            (work.path().join(".agents/skills/aws"), "inherited-aws"),
            (work.path().join(".boid/skills/other"), "cwd-skill"),
            (root.join("gmcpNOW"), "gmcpNOW"),
        ] {
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("SKILL.md"), format!("---\nname: {name}\ndescription: Read existing documents\n---\nRead scripts/README.md.\n")).unwrap();
        }
        let scripts = root.join("gmcpNOW/scripts");
        fs::create_dir_all(&scripts).unwrap();
        fs::write(
            scripts.join("README.md"),
            "Complete supporting instructions",
        )
        .unwrap();
        let snapshot = scan(work.path(), Some(&root));
        let names: Vec<_> = snapshot.skills.values().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"gmcpNOW") && names.contains(&"humanizer"));
        assert!(!names.contains(&"inherited-aws") && !names.contains(&"cwd-skill"));
        let loaded = super::super::read(&snapshot.skills, r#"{"name":"gmcpNOW"}"#);
        let directory = PathBuf::from(loaded["directory"].as_str().unwrap());
        assert_eq!(
            fs::read_to_string(directory.join("scripts/README.md")).unwrap(),
            "Complete supporting instructions"
        );
        assert_eq!(scan(work.path(), None).skills.len(), 1);
    }
}
