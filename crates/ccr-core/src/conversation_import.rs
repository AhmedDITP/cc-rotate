use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use uuid::Uuid;

use crate::lock::{DirLock, LockOptions};
use crate::secret::create_private_dir;

#[derive(Debug, Default, Serialize)]
pub struct ImportSummary {
    pub imported: usize,
    pub skipped: usize,
}

/// Use Claude Code's on-disk project names so custom names and long paths work too.
pub fn list_projects(source_profile: &Path) -> Result<Vec<String>> {
    let projects = source_profile.join("projects");
    require_directory(&projects)?;
    let mut names = Vec::new();
    for entry in fs::read_dir(projects)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Ok(name) = entry.file_name().into_string()
            && validate_project(&name).is_ok()
            && !transcripts(&entry.path())?.is_empty()
        {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

pub fn import_project(
    source_profile: &Path,
    destination_profile: &Path,
    project: &str,
    session: Option<&str>,
) -> Result<ImportSummary> {
    validate_project(project)?;
    let session = session
        .map(Uuid::parse_str)
        .transpose()
        .context("invalid Claude Code session ID")?;
    let source = source_profile.join("projects");
    require_directory(&source)?;
    let project_source = source.join(project);
    require_directory(&project_source)?;
    let mut entries = transcripts(&project_source)?;
    entries.retain(|(id, _)| session.is_none_or(|selected| *id == selected));
    if session.is_some() && entries.is_empty() {
        bail!("the session was not found in the selected project");
    }
    if entries.is_empty() {
        return Ok(ImportSummary::default());
    }

    let source_profile = dunce::canonicalize(source_profile)?;
    let destination_profile = dunce::canonicalize(destination_profile)
        .context("rotation profile does not exist; run cc-rotate-ctl setup first")?;
    ensure!(
        !destination_profile.starts_with(&source_profile)
            && !source_profile.starts_with(&destination_profile),
        "source and rotation profiles must be separate directories"
    );
    let destination = destination_profile.join("projects");
    create_project_directory(&destination)?;
    let _lock = DirLock::acquire(
        &destination.join(".cc-rotate-import.lock"),
        LockOptions::claude(Duration::from_secs(10)),
    )?;
    let project_destination = destination.join(project);
    create_project_directory(&project_destination)?;
    let mut known = HashSet::new();
    for entry in fs::read_dir(destination)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            known.extend(transcripts(&entry.path())?.into_iter().map(|(id, _)| id));
        }
    }

    let mut summary = ImportSummary::default();
    for (id, path) in entries {
        if known.contains(&id)
            || !copy_transcript(&path, &project_destination.join(format!("{id}.jsonl")))?
        {
            summary.skipped += 1;
        } else {
            known.insert(id);
            summary.imported += 1;
        }
    }
    Ok(summary)
}

fn validate_project(project: &str) -> Result<()> {
    let mut components = Path::new(project).components();
    ensure!(
        !project.starts_with('.')
            && !project.contains(['/', '\\', ':'])
            && matches!(components.next(), Some(Component::Normal(_)))
            && components.next().is_none(),
        "use a single Claude Code project directory name"
    );
    Ok(())
}

fn require_directory(path: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(path)
            .with_context(|| format!("reading {}", path.display()))?
            .is_dir(),
        "{} must be a directory, independent of any symbolic link",
        path.display()
    );
    Ok(())
}

fn create_project_directory(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => create_private_dir(path)?,
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        Ok(_) => {}
    }
    require_directory(path)
}

fn transcripts(project: &Path) -> Result<Vec<(Uuid, PathBuf)>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(project)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_file()
            && path.extension().is_some_and(|ext| ext == "jsonl")
            && let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
            && let Ok(id) = Uuid::parse_str(stem)
        {
            entries.push((id, path));
        }
    }
    entries.sort_unstable();
    Ok(entries)
}

fn copy_transcript(source: &Path, destination: &Path) -> Result<bool> {
    let source_file =
        File::open(source).with_context(|| format!("opening {}", source.display()))?;
    // The source might still be open in Claude Code. Copy only the bytes already present.
    let metadata = source_file.metadata()?;
    let mut reader = BufReader::new(source_file.take(metadata.len()));
    let parent = destination.parent().context("missing project directory")?;
    let temporary = parent.join(format!(".conversation-{}.tmp", Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    let result = (|| -> Result<bool> {
        let mut line = Vec::new();
        let mut wrote = false;
        while reader.read_until(b'\n', &mut line)? != 0 {
            ensure!(
                line.ends_with(b"\n") || serde_json::from_slice::<serde_json::Value>(&line).is_ok(),
                "incomplete final line in {}; retry after Claude Code finishes writing",
                source.display()
            );
            file.write_all(&line)?;
            wrote = true;
            line.clear();
        }
        ensure!(wrote, "no complete data in {}", source.display());
        filetime::set_file_handle_times(
            &file,
            None,
            Some(filetime::FileTime::from_last_modification_time(&metadata)),
        )?;
        file.sync_all()?;
        drop(file);
        match fs::hard_link(&temporary, destination) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e).with_context(|| format!("publishing {}", destination.display())),
        }
    })();
    let _ = fs::remove_file(temporary);
    result
}
