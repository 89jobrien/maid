//! Scans files, previews and applies organization rules, converts documents, and supports undo.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::config::{Config, ResolvedRoute};
use crate::error::MaidError;

pub struct FileEntry {
    pub path: PathBuf,
    pub folder: String,
    /// Filename-pattern route that overrides the extension-based destination.
    pub route: Option<ResolvedRoute>,
}

impl FileEntry {
    /// The directory this entry should land in, honouring a route if present.
    ///
    /// Quarantine still wins: a file whose secrets were detected is diverted by
    /// the caller before this is consulted.
    fn dest_dir(&self, dir: &Path, config: &Config) -> PathBuf {
        match &self.route {
            Some(route) => route.destination().to_path_buf(),
            None => config.destination(&self.folder, dir),
        }
    }

    /// The final filename for this entry, applying the route's rename template
    /// when one is configured. `ext` is the destination extension, which differs
    /// from the source extension for converted files.
    fn target_name(&self, ext: &str, fallback: &str) -> String {
        match &self.route {
            Some(route) => {
                let stem = self
                    .path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default();
                route.target_name(stem, ext, &self.path, fallback)
            }
            None => fallback.to_string(),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct LogEntry {
    pub from: String,
    pub to: String,
}

const JOURNAL_FILE: &str = ".maid_log.jsonl";
const LEGACY_LOG_FILE: &str = ".maid_log.json";
const NOTES_EXTENSIONS: &[&str] = &["md", "mdx"];
const SECS_PER_DAY: u64 = 86400;
const MAX_DISAMBIGUATION_ATTEMPTS: u32 = 1000;
const AUDIT_SUMMARY_PREFIX: &str = "Audit report:";
const AUDIT_TOTAL_MARKER: &str = "total match(es)";

/// Collects visible files in a directory and classifies them by extension.
pub fn scan(dir: &Path, config: &Config) -> Result<Vec<FileEntry>, MaidError> {
    if !dir.is_dir() {
        return Err(MaidError::InvalidDirectory(
            dir.to_string_lossy().to_string(),
        ));
    }

    let entries = fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_file())
        .filter(|e| {
            e.path()
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| !n.starts_with('.'))
                .unwrap_or(false)
        })
        .map(|e| {
            let path = e.path();
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            let folder = config.classify(ext).to_string();
            let route = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| config.route_for(n))
                .cloned();
            FileEntry {
                path,
                folder,
                route,
            }
        })
        .collect();

    Ok(entries)
}

/// Prints the actions Maid would take without changing any files.
pub fn preview(entries: &[FileEntry], dir: &Path, config: &Config) -> Result<(), MaidError> {
    if entries.is_empty() {
        println!("Nothing to organise.");
        return Ok(());
    }

    println!("\nPreview - no files will be moved:\n");
    let mut noted = 0;

    for entry in entries {
        let filename = entry
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");

        let ext = entry
            .path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");

        let action = config.action_for(&entry.folder);

        if action == "note" {
            let age = file_age_days(&entry.path);
            let stale_threshold = config.stale_days(&entry.folder);
            let is_stale = stale_threshold.is_some_and(|t| age >= t);

            if is_stale {
                println!(" {} -> ARCHIVE (stale, {} days old)", filename, age);
            } else {
                println!(" {} [NOTED] ({} days old)", filename, age);
                noted += 1;
            }
            continue;
        }

        if let Some(tool) = config.converter_for(ext) {
            let md_name = entry.target_name("md", &swap_ext(filename, "md"));
            let route_note = entry
                .route
                .as_ref()
                .map(|r| format!(" via route '{}' -> {}", r.name(), r.destination().display()))
                .unwrap_or_default();
            println!(
                " {} -> CONVERT ({}) -> {}{}; secret scan may divert it",
                filename, tool, md_name, route_note
            );
        } else if is_notes_ext(ext) && !obfsck_check(&entry.path) {
            println!(
                " {} -> QUARANTINE ({})",
                filename,
                config.quarantine_dir().display()
            );
        } else {
            let dest = entry.dest_dir(dir, config);
            let name = entry.target_name(ext, filename);
            let resolved = resolve_destination(dest.join(name))?;
            println!(" {} -> {}", filename, resolved.display());
        }
    }

    let actionable = entries.len() - noted;
    println!(
        "\n{} file(s) would be processed, {} noted in place.",
        actionable, noted
    );

    Ok(())
}

/// Applies configured move, note, conversion, quarantine, and archive actions.
pub fn organise(dir: &Path, entries: &[FileEntry], config: &Config) -> Result<(), MaidError> {
    let mut moved = 0;
    let mut converted = 0;
    let mut quarantined = 0;
    let mut noted = 0;
    let mut stale_archived = 0;

    // Start a fresh journal for this run. Required: append_log_entry opens in
    // append mode, so without this a run would inherit the previous run's
    // entries and undo would replay stale moves.
    fs::write(dir.join(JOURNAL_FILE), "")?;

    for entry in entries {
        let filename_os = entry
            .path
            .file_name()
            .ok_or_else(|| MaidError::Io(std::io::Error::other("Invalid filename")))?;
        let filename = filename_os.to_string_lossy();

        let ext = entry
            .path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");

        let action = config.action_for(&entry.folder);

        // --- Note-only categories (e.g. diagnostics) ---
        if action == "note" {
            let age = file_age_days(&entry.path);
            let stale_threshold = config.stale_days(&entry.folder);
            let is_stale = stale_threshold.is_some_and(|t| age >= t);

            if is_stale {
                let archive_dir = config.archive_dir();
                if !archive_dir.exists() {
                    fs::create_dir_all(&archive_dir)?;
                }
                let now = Utc::now().format("%Y%m%d");
                let archived_name = format!("{}-{}", now, filename);
                let archive_dest = resolve_destination(archive_dir.join(&archived_name))?;

                fs::rename(&entry.path, &archive_dest)?;

                // Journal only after the move landed, so a failed rename never
                // leaves an entry undo would try to replay.
                append_log_entry(
                    dir,
                    &LogEntry {
                        from: entry.path.to_string_lossy().to_string(),
                        to: archive_dest.to_string_lossy().to_string(),
                    },
                )?;

                println!(" {} -> ARCHIVED (stale, {} days old)", filename, age);
                stale_archived += 1;
            } else {
                println!(" {} [NOTED] ({} days old)", filename, age);
                noted += 1;
            }
            continue;
        }

        // --- Conversion pipeline ---
        if let Some(tool) = config.converter_for(ext) {
            let default_md = swap_ext(&filename, "md");
            let md_name = entry.target_name("md", &default_md);
            let md_path = entry.path.with_file_name(&md_name);

            let ok = convert_file(tool, &entry.path, &md_path);
            if !ok {
                eprintln!(" FAILED to convert: {}", filename);
                continue;
            }

            inject_frontmatter(&md_path, dir, Some(&entry.path))?;

            let is_clean = obfsck_check(&md_path);
            let md_dest_dir = if is_clean {
                // A route overrides the "notes" default for converted output;
                // otherwise converted markdown lands where notes are configured.
                entry.dest_dir(dir, config)
            } else {
                quarantined += 1;
                config.quarantine_dir()
            };

            if !md_dest_dir.exists() {
                fs::create_dir_all(&md_dest_dir)?;
            }

            let md_destination = resolve_destination(md_dest_dir.join(&md_name))?;
            fs::rename(&md_path, &md_destination)?;

            let archive_dir = config.archive_dir();
            if !archive_dir.exists() {
                fs::create_dir_all(&archive_dir)?;
            }
            let now = Utc::now().format("%Y%m%d");
            let archived_name = format!("{}-{}", now, filename);
            let archive_dest = resolve_destination(archive_dir.join(&archived_name))?;
            fs::rename(&entry.path, &archive_dest)?;

            append_log_entry(
                dir,
                &LogEntry {
                    from: entry.path.to_string_lossy().to_string(),
                    to: archive_dest.to_string_lossy().to_string(),
                },
            )?;
            append_log_entry(
                dir,
                &LogEntry {
                    from: "(converted)".to_string(),
                    to: md_destination.to_string_lossy().to_string(),
                },
            )?;

            if is_clean {
                println!(
                    " {} -> {} (converted) + archived",
                    filename,
                    md_dest_dir.display()
                );
            } else {
                eprintln!(" {} -> QUARANTINED (converted, secrets detected)", filename);
            }

            converted += 1;
            continue;
        }

        // --- Notes: obfsck gate ---
        let is_quarantined = is_notes_ext(ext) && !obfsck_check(&entry.path);

        let dest_dir = if is_quarantined {
            config.quarantine_dir()
        } else {
            entry.dest_dir(dir, config)
        };

        if !dest_dir.exists() {
            fs::create_dir_all(&dest_dir)?;
        }

        if is_notes_ext(ext) && !is_quarantined {
            inject_frontmatter(&entry.path, dir, None)?;
        }

        let routed_name = entry.target_name(ext, &filename);
        let destination = resolve_destination(dest_dir.join(routed_name))?;

        fs::rename(&entry.path, &destination)?;

        // Journal only after the move landed, so a failed rename never leaves
        // an entry undo would try to replay.
        append_log_entry(
            dir,
            &LogEntry {
                from: entry.path.to_string_lossy().to_string(),
                to: destination.to_string_lossy().to_string(),
            },
        )?;

        if is_quarantined {
            eprintln!(" {} -> QUARANTINED ({})", filename, dest_dir.display());
            quarantined += 1;
        } else {
            println!(" {} -> {}", filename, dest_dir.display());
            moved += 1;
        }
    }

    println!(
        "\n{} moved, {} converted, {} quarantined, {} noted, {} stale archived.",
        moved, converted, quarantined, noted, stale_archived
    );

    Ok(())
}

/// Restores `to` to `from` for one log entry.
///
/// Returns `MaidError::UndoFailed` if a file already exists at `from`;
/// never overwrites user data. Unlike `resolve_destination` this does not
/// suffix: the original filename recorded in the journal is authoritative.
fn restore_entry(from: &Path, to: &Path) -> Result<(), MaidError> {
    if from.exists() {
        return Err(MaidError::UndoFailed(format!(
            "cannot restore: {} already exists",
            from.display()
        )));
    }
    fs::rename(to, from)?;
    Ok(())
}

/// Reverses the moves recorded by the directory's most recent Maid run.
pub fn undo(dir: &Path) -> Result<(), MaidError> {
    let (log_path, log) = read_log(dir)?;

    for entry in &log {
        if entry.from == "(converted)" {
            let _ = fs::remove_file(&entry.to);
            println!(" Removed converted: {}", entry.to);
        } else {
            restore_entry(Path::new(&entry.from), Path::new(&entry.to))?;
            println!(" Restored: {}", entry.from);
        }
    }

    let category_dirs = log
        .iter()
        .filter_map(|e| Path::new(&e.to).parent().map(|p| p.to_path_buf()))
        .collect::<HashSet<_>>();

    for folder in category_dirs {
        if folder != dir {
            let _ = fs::remove_dir(&folder);
        }
    }

    fs::remove_file(&log_path)?;
    println!("\n{} action(s) undone.", log.len());

    Ok(())
}

fn is_notes_ext(ext: &str) -> bool {
    NOTES_EXTENSIONS.contains(&ext.to_lowercase().as_str())
}

fn file_age_days(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
        .map(|d| d.as_secs() / SECS_PER_DAY)
        .unwrap_or(0)
}

/// Extracts the total match count from an `obfsck redact --audit` report.
///
/// obfsck writes the summary to stderr as:
/// `Audit report: <n> pattern type(s), <m> total match(es)`
///
/// Returns `None` when the summary is absent or malformed, which callers treat
/// as "no verdict available" rather than as clean or dirty.
fn audit_match_count(report: &str) -> Option<usize> {
    let summary = report
        .lines()
        .find(|line| line.trim_start().starts_with(AUDIT_SUMMARY_PREFIX))?;
    let (counts, _) = summary.split_once(AUDIT_TOTAL_MARKER)?;
    let digits: String = counts
        .trim_end()
        .chars()
        .rev()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.chars().rev().collect::<String>().parse().ok()
}

/// Secret-scans a file, returning true when it is safe to keep.
///
/// Detection reads the match count from `obfsck redact --audit`. obfsck's
/// `redact` exit code is always 0 whether or not it finds anything, so it
/// carries no verdict, and comparing redacted output against the original is
/// unreliable because obfsck normalises trailing newlines and CRLF endings.
///
/// Every failure to obtain a verdict — obfsck missing, non-zero exit, or an
/// unreadable report — is reported as clean with a warning. Treating a tool
/// error as "dirty" quarantines every note, which is the failure this
/// integration previously had.
fn obfsck_check(path: &Path) -> bool {
    let Ok(output) = Command::new("obfsck")
        .arg("redact")
        .arg("--audit")
        .arg(path)
        .output()
    else {
        eprintln!(" WARNING: obfsck not found, skipping secret check");
        return true;
    };

    if !output.status.success() {
        eprintln!(
            " WARNING: obfsck exited {} on {}, skipping secret check",
            output.status,
            path.display()
        );
        return true;
    }

    let report = String::from_utf8_lossy(&output.stderr);
    match audit_match_count(&report) {
        Some(0) => true,
        Some(total) => {
            eprintln!(" {} secret match(es) in {}", total, path.display());
            false
        }
        None => {
            eprintln!(
                " WARNING: no obfsck audit report for {}, skipping secret check",
                path.display()
            );
            true
        }
    }
}

fn inject_frontmatter(
    path: &Path,
    source_dir: &Path,
    converted_from: Option<&Path>,
) -> Result<(), MaidError> {
    let content = fs::read_to_string(path)?;

    if content.starts_with("---\n") {
        return Ok(());
    }

    let source_dir_name = source_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown");

    let now = Utc::now().format("%Y-%m-%dT%H:%M:%SZ");

    let converted_line = match converted_from {
        Some(orig) => format!("converted_from: {}\n", orig.display()),
        None => String::new(),
    };

    let frontmatter = format!(
        "---\nsource: {}\nmoved_by: maid\nmoved_at: {}\noriginal_dir: {}\n{}---\n\n",
        path.display(),
        now,
        source_dir_name,
        converted_line,
    );

    fs::write(path, format!("{}{}", frontmatter, content))?;

    Ok(())
}

fn convert_file(tool: &str, input: &Path, output: &Path) -> bool {
    match tool {
        "marker" => convert_with_marker(input, output),
        "mutool" => convert_with_mutool(input, output),
        _ => convert_with_pandoc(input, output),
    }
}

fn convert_with_pandoc(input: &Path, output: &Path) -> bool {
    match Command::new("pandoc")
        .arg(input)
        .arg("-t")
        .arg("markdown")
        .arg("-o")
        .arg(output)
        .output()
    {
        Ok(out) => {
            if !out.status.success() {
                eprintln!(" pandoc error: {}", String::from_utf8_lossy(&out.stderr));
            }
            out.status.success()
        }
        Err(e) => {
            eprintln!(" Failed to run pandoc: {}", e);
            false
        }
    }
}

/// marker_single writes output to <output_dir>/<stem>/<stem>.md
/// We pass the input's parent as --output_dir, then move the .md to the
/// expected output path and clean up.
///
/// --output_dir must be explicit. When it is omitted this build defaults to a
/// `conversion_results` directory inside the marker-pdf package itself, so the
/// output lands in the tool's site-packages and never reaches the input's
/// directory — the conversion silently succeeds and no file appears.
fn convert_with_marker(input: &Path, output: &Path) -> bool {
    let stem = input.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let parent = input.parent().unwrap_or(Path::new("."));

    let result = Command::new("marker_single")
        .arg(input)
        .arg("--disable_image_extraction")
        .arg("--output_dir")
        .arg(parent)
        .output();

    match result {
        Ok(out) => {
            if !out.status.success() {
                eprintln!(
                    " marker_single error: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                return false;
            }

            // marker_single creates <output_dir>/<stem>/<stem>.md
            let marker_dir = parent.join(stem);
            let marker_md = marker_dir.join(format!("{}.md", stem));

            if marker_md.exists() {
                if let Err(e) = fs::rename(&marker_md, output) {
                    eprintln!(" Failed to move marker output: {}", e);
                    return false;
                }
                // Clean up the marker output directory
                let _ = fs::remove_dir_all(&marker_dir);
                true
            } else {
                eprintln!(" marker_single produced no output for {}", stem);
                // Clean up if directory was created
                let _ = fs::remove_dir_all(&marker_dir);
                false
            }
        }
        Err(e) => {
            eprintln!(" Failed to run marker_single: {}", e);
            false
        }
    }
}

/// Use mutool to extract text from PDF and wrap as markdown.
fn convert_with_mutool(input: &Path, output: &Path) -> bool {
    let result = Command::new("mutool")
        .args(["convert", "-F", "text", "-o", "-"])
        .arg(input)
        .output();

    match result {
        Ok(out) => {
            if !out.status.success() {
                eprintln!(" mutool error: {}", String::from_utf8_lossy(&out.stderr));
                return false;
            }
            let text = String::from_utf8_lossy(&out.stdout);
            match fs::write(output, text.as_ref()) {
                Ok(()) => true,
                Err(e) => {
                    eprintln!(" Failed to write mutool output: {}", e);
                    false
                }
            }
        }
        Err(e) => {
            eprintln!(" Failed to run mutool: {}", e);
            false
        }
    }
}

fn swap_ext(filename: &str, new_ext: &str) -> String {
    match filename.rsplit_once('.') {
        Some((stem, _)) => format!("{}.{}", stem, new_ext),
        None => format!("{}.{}", filename, new_ext),
    }
}

/// Splits `name` into (stem, extension) for suffix insertion.
///
/// A name with no dot yields `(name, "")`. A pure dotfile such as
/// `.gitignore` has no stem, so it is returned whole as the stem — this
/// keeps `.gitignore` from becoming `-1.gitignore`.
fn split_name(name: &str) -> (&str, &str) {
    match name.rsplit_once('.') {
        Some(("", _)) => (name, ""),
        Some((stem, ext)) => (stem, ext),
        None => (name, ""),
    }
}

/// Builds the `n`-th disambiguated candidate for `stem`/`ext`.
fn disambiguated(stem: &str, ext: &str, n: u32) -> String {
    if ext.is_empty() {
        format!("{}-{}", stem, n)
    } else {
        format!("{}-{}.{}", stem, n, ext)
    }
}

/// Resolves `desired` to a path that does not exist by inserting a `-N`
/// suffix before the extension, incrementing from 1.
///
/// Fast path: returns `desired` unchanged when that path is already free,
/// so non-colliding files keep byte-identical destinations.
///
/// Returns `MaidError::DestinationExhausted` when
/// `MAX_DISAMBIGUATION_ATTEMPTS` candidates are exhausted. Never falls back
/// to overwriting.
fn resolve_destination(desired: PathBuf) -> Result<PathBuf, MaidError> {
    if !desired.exists() {
        return Ok(desired);
    }

    let parent = desired
        .parent()
        .map_or_else(PathBuf::new, Path::to_path_buf);
    let name = desired
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (stem, ext) = split_name(&name);

    for n in 1..=MAX_DISAMBIGUATION_ATTEMPTS {
        let candidate = parent.join(disambiguated(stem, ext, n));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }

    Err(MaidError::DestinationExhausted(format!(
        "no free name for '{}' in '{}' after {} attempts",
        name,
        parent.display(),
        MAX_DISAMBIGUATION_ATTEMPTS
    )))
}

/// Appends one `LogEntry` as a single JSON line, creating the journal if
/// absent. Called immediately after each successful move so a run that fails
/// partway still leaves a replayable record of everything already done.
fn append_log_entry(dir: &Path, entry: &LogEntry) -> Result<(), MaidError> {
    let line = serde_json::to_string(entry)?;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(JOURNAL_FILE))?;
    writeln!(file, "{}", line)?;
    Ok(())
}

/// Reads the undo journal for `dir`, preferring `JOURNAL_FILE` and falling
/// back to the legacy `LEGACY_LOG_FILE` array. Unparseable trailing lines are
/// skipped so a torn final append does not lose earlier entries.
///
/// Returns the file it actually read so the caller removes the right one.
fn read_log(dir: &Path) -> Result<(PathBuf, Vec<LogEntry>), MaidError> {
    let journal = dir.join(JOURNAL_FILE);
    if journal.exists() {
        let contents = fs::read_to_string(&journal)?;
        let mut entries = Vec::new();
        for line in contents.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<LogEntry>(trimmed) {
                entries.push(entry);
            }
        }
        return Ok((journal, entries));
    }

    let legacy = dir.join(LEGACY_LOG_FILE);
    if legacy.exists() {
        let contents = fs::read_to_string(&legacy)?;
        let entries: Vec<LogEntry> =
            serde_json::from_str(&contents).map_err(|e| MaidError::UndoFailed(e.to_string()))?;
        return Ok((legacy, entries));
    }

    Err(MaidError::UndoFailed(
        "No undo log found. Has maid been run here?".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn swap_ext_replaces_final_extension() {
        assert_eq!(swap_ext("invoice.pdf", "md"), "invoice.md");
        assert_eq!(swap_ext("a.b.pdf", "md"), "a.b.md");
    }

    #[test]
    fn swap_ext_appends_when_no_extension() {
        assert_eq!(swap_ext("README", "md"), "README.md");
    }

    #[test]
    fn notes_extensions_are_recognised() {
        assert!(is_notes_ext("md"));
        assert!(is_notes_ext("mdx"));
        assert!(is_notes_ext("MD"));
        assert!(!is_notes_ext("txt"));
        assert!(!is_notes_ext(""));
    }

    #[test]
    fn log_entry_round_trips_through_json() {
        let entries = vec![
            LogEntry {
                from: "/dl/invoice.pdf".into(),
                to: "/archive/20260927-invoice.pdf".into(),
            },
            LogEntry {
                from: "(converted)".into(),
                to: "/notes/invoice.md".into(),
            },
        ];
        let json = serde_json::to_string(&entries).expect("serialise log");
        let back: Vec<LogEntry> = serde_json::from_str(&json).expect("deserialise log");

        assert_eq!(back.len(), 2);
        assert_eq!(back[0].from, "/dl/invoice.pdf");
        assert_eq!(back[0].to, "/archive/20260927-invoice.pdf");
        assert_eq!(back[1].from, "(converted)");
        assert_eq!(back[1].to, "/notes/invoice.md");
    }

    #[test]
    fn scan_rejects_missing_directory() {
        let config = crate::config::Config::defaults();
        let result = scan(Path::new("/definitely/not/here/maid-test"), &config);
        assert!(matches!(result, Err(MaidError::InvalidDirectory(_))));
    }

    #[test]
    fn scan_skips_hidden_files_and_subdirectories() {
        let dir = std::env::temp_dir().join("maid-scan-hidden-test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("subdir")).expect("create temp dir");
        fs::write(dir.join("visible.jpg"), b"x").expect("write visible file");
        fs::write(dir.join(".hidden.jpg"), b"x").expect("write hidden file");
        fs::write(dir.join("subdir/nested.jpg"), b"x").expect("write nested file");

        let config = crate::config::Config::defaults();
        let entries = scan(&dir, &config).expect("scan succeeds");

        let names: Vec<String> = entries
            .iter()
            .map(|e| {
                e.path
                    .file_name()
                    .expect("name")
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();

        assert_eq!(names, vec!["visible.jpg".to_string()]);
        assert_eq!(entries[0].folder, "images");

        fs::remove_dir_all(&dir).expect("clean up temp dir");
    }

    #[test]
    fn file_age_days_is_zero_for_missing_file() {
        assert_eq!(
            file_age_days(Path::new("/definitely/not/here/maid-test")),
            0
        );
    }

    #[test]
    fn audit_match_count_reads_clean_report() {
        let report = "Audit report: 0 pattern type(s), 0 total match(es)\n";
        assert_eq!(audit_match_count(report), Some(0));
    }

    #[test]
    fn audit_match_count_reads_dirty_report() {
        let report = "Audit report: 1 pattern type(s), 1 total match(es)\n  \
                      [REDACTED-AWS-KEY]                  1\n";
        assert_eq!(audit_match_count(report), Some(1));
    }

    #[test]
    fn audit_match_count_reads_multi_digit_total() {
        let report = "Audit report: 3 pattern type(s), 42 total match(es)\n";
        assert_eq!(audit_match_count(report), Some(42));
    }

    #[test]
    fn audit_match_count_ignores_absence_of_a_report() {
        assert_eq!(audit_match_count(""), None);
        assert_eq!(audit_match_count("some unrelated stderr\n"), None);
    }

    #[test]
    fn audit_match_count_rejects_malformed_total() {
        // Present but unparseable: must be None, never a fabricated zero.
        assert_eq!(
            audit_match_count("Audit report: many total match(es)\n"),
            None
        );
    }

    #[test]
    fn audit_match_count_tolerates_a_summary_without_the_total_marker() {
        assert_eq!(audit_match_count("Audit report: 0 pattern type(s)\n"), None);
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("maid-test-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn cleanup(dir: &Path) {
        fs::remove_dir_all(dir).expect("clean up temp dir");
    }

    fn notes_config(dest: &Path) -> crate::config::Config {
        let categories = HashMap::from([("notes".to_string(), vec!["md".to_string()])]);
        let destinations = HashMap::from([("notes".to_string(), dest.to_path_buf())]);
        crate::config::test_config_with(categories, destinations)
    }

    /// Config whose `notes` destination is deliberately a decoy, so a passing
    /// test proves the route won rather than the default destination.
    fn routed_config(route_dest: &Path, default_dest: &Path) -> crate::config::Config {
        let categories = HashMap::from([("notes".to_string(), vec!["md".to_string()])]);
        let destinations = HashMap::from([("notes".to_string(), default_dest.to_path_buf())]);
        let routes = vec![crate::config::Route {
            name: "persona".into(),
            patterns: vec!["*persona*".into()],
            destination: route_dest.to_string_lossy().to_string(),
            rename: Some("persona-{date}.md".into()),
            date_source: crate::config::DateSource::Stem,
        }];
        crate::config::test_config_with_routes(categories, destinations, routes)
    }

    #[test]
    fn route_overrides_default_destination_and_renames_file() {
        let root = temp_dir("route-move");
        let src = root.join("src");
        let routed = root.join("routed");
        let decoy = root.join("decoy");
        fs::create_dir_all(&src).expect("src");
        fs::write(src.join("team_persona-20260427.md"), b"# persona\n").expect("write");

        let config = routed_config(&routed, &decoy);
        let entries = scan(&src, &config).expect("scan");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].route.as_ref().map(|r| r.name()),
            Some("persona"),
            "the route must attach at scan time"
        );

        organise(&src, &entries, &config).expect("organise");

        assert!(
            routed.join("persona-2026-04-27.md").exists(),
            "routed file must be renamed and placed by the route"
        );
        assert!(
            !decoy.exists(),
            "the default destination must not be used for a routed file"
        );
        cleanup(&root);
    }

    #[test]
    fn unrouted_files_still_use_the_default_destination() {
        let root = temp_dir("route-passthrough");
        let src = root.join("src");
        let routed = root.join("routed");
        let decoy = root.join("decoy");
        fs::create_dir_all(&src).expect("src");
        fs::write(src.join("ordinary.md"), b"# ordinary\n").expect("write");

        let config = routed_config(&routed, &decoy);
        let entries = scan(&src, &config).expect("scan");
        assert!(entries[0].route.is_none(), "no pattern should match");

        organise(&src, &entries, &config).expect("organise");

        assert!(decoy.join("ordinary.md").exists());
        assert!(!routed.exists());
        cleanup(&root);
    }

    #[cfg(unix)]
    #[test]
    fn journal_records_completed_moves_when_a_later_move_fails() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_dir("durable");
        let src = root.join("src");
        let good = root.join("good");
        let locked = root.join("locked");
        fs::create_dir_all(&src).expect("src");
        fs::create_dir_all(&good).expect("good");
        fs::create_dir_all(&locked).expect("locked");
        fs::write(src.join("ok.rs"), b"fn main() {}\n").expect("ok file");
        fs::write(src.join("blocked.txt"), b"blocked\n").expect("blocked file");

        // r-x: readable and traversable, not writable. The move into it fails
        // with EACCES, after the first file has already been moved.
        // Extensions are distinct and neither is a notes extension: matching
        // both on `md` would collide in the flat extension->category table,
        // and `md` would drag in the obfsck gate.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).expect("lock dir");

        let categories = HashMap::from([
            ("ok".to_string(), vec!["rs".to_string()]),
            ("blocked".to_string(), vec!["txt".to_string()]),
        ]);
        let destinations = HashMap::from([
            ("ok".to_string(), good.clone()),
            ("blocked".to_string(), locked.clone()),
        ]);
        let config = crate::config::test_config_with(categories, destinations);

        let mut entries = scan(&src, &config).expect("scan");
        // scan() returns readdir order, which differs by platform; pin the
        // blocked file last so a completed move precedes the failure.
        entries.sort_by_key(|e| e.path.ends_with("blocked.txt"));
        let result = organise(&src, &entries, &config);
        assert!(result.is_err(), "the locked move must fail");

        let (log_path, log) = read_log(&src).expect("journal readable");
        assert_eq!(log.len(), 1, "the completed move must be recorded");
        assert_eq!(log[0].from, src.join("ok.rs").to_string_lossy());

        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).expect("unlock");
        fs::remove_file(&log_path).expect("drop journal");
        cleanup(&root);
    }

    #[test]
    fn journal_round_trips_one_entry_per_line() {
        let dir = temp_dir("journal-roundtrip");
        let entries = vec![
            LogEntry {
                from: "/dl/a.md".into(),
                to: "/inbox/a.md".into(),
            },
            LogEntry {
                from: "(converted)".into(),
                to: "/inbox/b.md".into(),
            },
        ];
        for entry in &entries {
            append_log_entry(&dir, entry).expect("append");
        }
        let (path, back) = read_log(&dir).expect("read");
        assert_eq!(path, dir.join(JOURNAL_FILE));
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].from, "/dl/a.md");
        assert_eq!(back[1].from, "(converted)");
        cleanup(&dir);
    }

    #[test]
    fn read_log_skips_a_torn_trailing_line() {
        let dir = temp_dir("journal-torn");
        let good = LogEntry {
            from: "/dl/a.md".into(),
            to: "/inbox/a.md".into(),
        };
        append_log_entry(&dir, &good).expect("append good");
        let path = dir.join(JOURNAL_FILE);
        let mut contents = fs::read_to_string(&path).expect("read");
        contents.push_str("{\"from\":\"/dl/b.md\",\"to\":\"/inbo");
        fs::write(&path, contents).expect("append torn");

        let (_, back) = read_log(&dir).expect("read");
        assert_eq!(back.len(), 1, "earlier entries must survive a torn tail");
        assert_eq!(back[0].from, "/dl/a.md");
        cleanup(&dir);
    }

    #[test]
    fn read_log_falls_back_to_the_legacy_array() {
        let dir = temp_dir("journal-legacy");
        let legacy = vec![LogEntry {
            from: "/dl/old.md".into(),
            to: "/inbox/old.md".into(),
        }];
        fs::write(
            dir.join(LEGACY_LOG_FILE),
            serde_json::to_string_pretty(&legacy).expect("serialise"),
        )
        .expect("write legacy");

        let (path, back) = read_log(&dir).expect("read");
        assert_eq!(path, dir.join(LEGACY_LOG_FILE));
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].from, "/dl/old.md");
        cleanup(&dir);
    }

    #[test]
    fn read_log_prefers_the_journal_over_the_legacy_file() {
        let dir = temp_dir("journal-both");
        append_log_entry(
            &dir,
            &LogEntry {
                from: "/dl/new.md".into(),
                to: "/inbox/new.md".into(),
            },
        )
        .expect("append");
        fs::write(
            dir.join(LEGACY_LOG_FILE),
            r#"[{"from":"/dl/old.md","to":"/inbox/old.md"}]"#,
        )
        .expect("write legacy");

        let (path, back) = read_log(&dir).expect("read");
        assert_eq!(path, dir.join(JOURNAL_FILE));
        assert_eq!(back[0].from, "/dl/new.md");
        cleanup(&dir);
    }

    #[test]
    fn restore_entry_refuses_to_overwrite_existing_file() {
        let dir = temp_dir("restore-guard");
        let to = dir.join("inbox.md");
        let from = dir.join("original.md");
        fs::write(&to, b"moved\n").expect("seed to");
        fs::write(&from, b"user wrote this after the run\n").expect("seed from");

        let result = restore_entry(&from, &to);
        assert!(matches!(result, Err(MaidError::UndoFailed(_))));
        assert_eq!(
            fs::read_to_string(&from).expect("read from"),
            "user wrote this after the run\n"
        );
        assert!(to.exists(), "the moved file must be left in place");
        cleanup(&dir);
    }

    #[test]
    fn restore_entry_moves_when_destination_is_free() {
        let dir = temp_dir("restore-ok");
        let to = dir.join("inbox.md");
        let from = dir.join("original.md");
        fs::write(&to, b"moved\n").expect("seed to");

        restore_entry(&from, &to).expect("restores");
        assert!(!to.exists(), "source must be gone");
        assert_eq!(fs::read_to_string(&from).expect("read from"), "moved\n");
        cleanup(&dir);
    }

    #[test]
    fn colliding_names_across_source_directories_both_survive() {
        let root = temp_dir("collision");
        let a = root.join("a");
        let b = root.join("b");
        let inbox = root.join("inbox");
        fs::create_dir_all(&a).expect("a");
        fs::create_dir_all(&b).expect("b");
        fs::write(a.join("collision.md"), b"# From A\n").expect("a file");
        fs::write(b.join("collision.md"), b"# From B\n").expect("b file");

        let config = notes_config(&inbox);

        let entries_a = scan(&a, &config).expect("scan a");
        organise(&a, &entries_a, &config).expect("organise a");
        let entries_b = scan(&b, &config).expect("scan b");
        organise(&b, &entries_b, &config).expect("organise b");

        let names: Vec<String> = fs::read_dir(&inbox)
            .expect("read inbox")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "both files must survive: {:?}", names);

        undo(&a).expect("undo a");
        undo(&b).expect("undo b");

        assert!(a.join("collision.md").exists(), "A must be restored");
        assert!(b.join("collision.md").exists(), "B must be restored");

        // Restored content carries maid's provenance frontmatter, so assert
        // identity rather than byte equality: each file must come back to its
        // own origin directory with its own body. Before the collision fix
        // this returned B's body under A's path.
        let a_text = fs::read_to_string(a.join("collision.md")).expect("read a");
        let b_text = fs::read_to_string(b.join("collision.md")).expect("read b");

        assert!(a_text.contains("# From A"), "A must hold A's body");
        assert!(!a_text.contains("# From B"), "A must not hold B's body");
        assert!(a_text.contains("original_dir: a"), "A keeps its own origin");

        assert!(b_text.contains("# From B"), "B must hold B's body");
        assert!(!b_text.contains("# From A"), "B must not hold A's body");
        assert!(b_text.contains("original_dir: b"), "B keeps its own origin");

        cleanup(&root);
    }

    #[test]
    fn resolve_destination_returns_free_path_unchanged() {
        let dir = temp_dir("resolve-fast");
        let desired = dir.join("invoice.md");
        let resolved = resolve_destination(desired.clone()).expect("resolves");
        assert_eq!(resolved, desired);
        cleanup(&dir);
    }

    #[test]
    fn resolve_destination_suffixes_before_extension() {
        let dir = temp_dir("resolve-suffix");
        fs::write(dir.join("invoice.md"), b"x").expect("seed");
        let resolved = resolve_destination(dir.join("invoice.md")).expect("resolves");
        assert_eq!(resolved.file_name().expect("name"), "invoice-1.md");
        cleanup(&dir);
    }

    #[test]
    fn resolve_destination_increments_past_existing_candidates() {
        let dir = temp_dir("resolve-increment");
        fs::write(dir.join("invoice.md"), b"x").expect("seed");
        fs::write(dir.join("invoice-1.md"), b"x").expect("seed");
        let resolved = resolve_destination(dir.join("invoice.md")).expect("resolves");
        assert_eq!(resolved.file_name().expect("name"), "invoice-2.md");
        cleanup(&dir);
    }

    #[test]
    fn resolve_destination_handles_names_without_extension() {
        let dir = temp_dir("resolve-noext");
        fs::write(dir.join("README"), b"x").expect("seed");
        let resolved = resolve_destination(dir.join("README")).expect("resolves");
        assert_eq!(resolved.file_name().expect("name"), "README-1");
        cleanup(&dir);
    }

    #[test]
    fn resolve_destination_treats_dotfile_as_stem() {
        let dir = temp_dir("resolve-dotfile");
        fs::write(dir.join(".gitignore"), b"x").expect("seed");
        let resolved = resolve_destination(dir.join(".gitignore")).expect("resolves");
        assert_eq!(resolved.file_name().expect("name"), ".gitignore-1");
        cleanup(&dir);
    }

    #[test]
    fn resolve_destination_errors_when_candidates_are_exhausted() {
        let dir = temp_dir("resolve-exhaust");
        fs::write(dir.join("invoice.md"), b"x").expect("seed");
        for n in 1..=MAX_DISAMBIGUATION_ATTEMPTS {
            fs::write(dir.join(format!("invoice-{}.md", n)), b"x").expect("seed");
        }
        let result = resolve_destination(dir.join("invoice.md"));
        assert!(matches!(result, Err(MaidError::DestinationExhausted(_))));
        cleanup(&dir);
    }
}
