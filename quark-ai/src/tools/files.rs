// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Tools that read and change the files of the workspace.

use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

use grep_matcher::Matcher;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, SearcherBuilder, sinks::UTF8};
use ignore::WalkBuilder;
use serde_json::Value;

use super::{
    ToolContext, ToolOutcome, flag, optional_number, optional_text,
    output::{diff_stats, unified_diff},
    path::{Resolved, Workspace},
    text,
};

const DEFAULT_LINES: u64 = 2000;
const MAX_LINE_CHARS: usize = 2000;
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_ENTRIES: usize = 500;
const MAX_FOUND: usize = 200;
const MAX_MATCHES: usize = 200;

fn workspace(ctx: &ToolContext) -> Result<Workspace, String> {
    Workspace::open(ctx.host.workspace_root())
}

/// Run blocking file-system work off the async threads.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| "The tool stopped unexpectedly.".to_owned())?
}

fn describe(error: &std::io::Error, what: &str, shown: &str) -> String {
    match error.kind() {
        std::io::ErrorKind::NotFound => format!("{shown} does not exist."),
        std::io::ErrorKind::PermissionDenied => format!("Quark is not allowed to {what} {shown}."),
        _ => format!("Could not {what} {shown}: {error}"),
    }
}

/// The text of a file on disk; binary files and very large ones are refused.
fn read_disk(file: &Resolved) -> Result<String, String> {
    let shown = &file.relative;
    let meta = std::fs::metadata(&file.real).map_err(|error| describe(&error, "read", shown))?;
    if meta.is_dir() {
        return Err(format!(
            "{shown} is a directory. Use list_directory to see what is in it."
        ));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!(
            "{shown} is too large to read ({} MB). Use search to find the part you need.",
            meta.len() / (1024 * 1024)
        ));
    }
    let bytes = std::fs::read(&file.real).map_err(|error| describe(&error, "read", shown))?;
    if bytes.iter().take(8192).any(|byte| *byte == 0) {
        return Err(format!("{shown} is a binary file."));
    }
    String::from_utf8(bytes).map_err(|_| format!("{shown} is not UTF-8 text."))
}

/// The current text of a file: the editor's unsaved copy when it is open
/// there, else what is on disk. The flag says whether it came from disk.
async fn current_text(ctx: &ToolContext, file: &Resolved) -> Result<(String, bool), String> {
    if let Some(open) = ctx.host.open_document_text(&file.ide).await {
        return Ok((open, false));
    }
    let file = file.clone();
    blocking(move || read_disk(&file))
        .await
        .map(|text| (text, true))
}

pub(super) async fn read_file(ctx: &ToolContext, args: &Value) -> Result<ToolOutcome, String> {
    let file = workspace(ctx)?.resolve(text(args, "path")?)?;
    let offset = optional_number(args, "offset")?.unwrap_or(1).max(1);
    let limit = optional_number(args, "limit")?
        .unwrap_or(DEFAULT_LINES)
        .max(1);
    let (content, _) = current_text(ctx, &file).await?;
    let total = content.lines().count() as u64;
    if total == 0 {
        return Ok(ToolOutcome::done(
            true,
            &format!("{} is empty.", file.relative),
            None,
            Vec::new(),
        ));
    }
    if offset > total {
        return Err(format!("{} has only {total} lines.", file.relative));
    }
    let mut out = String::new();
    let last = (offset + limit - 1).min(total);
    for (index, line) in content
        .lines()
        .enumerate()
        .skip(offset as usize - 1)
        .take(limit as usize)
    {
        let line = line.trim_end_matches('\r');
        out.push_str(&format!("{:>6}\t", index + 1));
        if line.chars().count() > MAX_LINE_CHARS {
            out.extend(line.chars().take(MAX_LINE_CHARS));
            out.push_str(" … (line shortened)");
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    if last < total {
        out.push_str(&format!(
            "\n(Lines {offset}–{last} of {total}. Use offset to read further.)\n"
        ));
    }
    Ok(ToolOutcome::done(true, &out, None, Vec::new()))
}

/// A walker that skips what Git ignores, whether or not the workspace is a
/// repository, and never enters `.git`.
fn walker(root: &Path, depth: Option<usize>) -> ignore::Walk {
    WalkBuilder::new(root)
        .max_depth(depth)
        .hidden(false)
        .require_git(false)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(|entry| entry.file_name() != ".git")
        .build()
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// The files and folders below `dir` as an indented tree, `depth` levels
/// deep and at most `limit` entries long. The flag says whether entries were
/// left out; an empty string means the folder is empty.
pub(crate) fn tree(dir: &Path, depth: usize, limit: usize) -> (String, bool) {
    let mut out = String::new();
    let mut shown = 0;
    for entry in walker(dir, Some(depth)).flatten() {
        if entry.depth() == 0 {
            continue;
        }
        if shown == limit {
            return (out, true);
        }
        shown += 1;
        let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
        out.push_str(&"  ".repeat(entry.depth() - 1));
        out.push_str(&entry.file_name().to_string_lossy());
        if is_dir {
            out.push('/');
        }
        out.push('\n');
    }
    (out, false)
}

pub(super) async fn list_directory(ctx: &ToolContext, args: &Value) -> Result<ToolOutcome, String> {
    let space = workspace(ctx)?;
    let dir = space.resolve(optional_text(args, "path")?.unwrap_or("."))?;
    let depth = optional_number(args, "depth")?.unwrap_or(2).clamp(1, 8) as usize;
    blocking(move || {
        if !dir.real.is_dir() {
            return Err(if dir.real.exists() {
                format!("{} is a file, not a directory.", dir.relative)
            } else {
                format!("{} does not exist.", dir.relative)
            });
        }
        let (mut out, more) = tree(&dir.real, depth, MAX_ENTRIES);
        if out.is_empty() {
            out = format!("{} is empty.", dir.relative);
        } else if more {
            out.push_str(&format!(
                "\n(Only the first {MAX_ENTRIES} entries are shown. List a subfolder or lower the depth.)\n"
            ));
        }
        Ok(ToolOutcome::done(true, &out, None, Vec::new()))
    })
    .await
}

pub(super) async fn find_files(ctx: &ToolContext, args: &Value) -> Result<ToolOutcome, String> {
    let space = workspace(ctx)?;
    let pattern = text(args, "pattern")?.trim().to_owned();
    let dir = space.resolve(optional_text(args, "path")?.unwrap_or("."))?;
    // A bare name pattern matches in any folder, as people expect.
    let anchored = if pattern.contains('/') {
        pattern.clone()
    } else {
        format!("**/{pattern}")
    };
    let glob = globset::GlobBuilder::new(&anchored)
        .literal_separator(true)
        .build()
        .map_err(|error| format!("`{pattern}` is not a valid glob pattern: {}", error.kind()))?
        .compile_matcher();
    blocking(move || {
        let root = space.real_root().to_path_buf();
        let mut found: Vec<(SystemTime, String)> = Vec::new();
        for entry in walker(&dir.real, None).flatten() {
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let below = relative(&dir.real, entry.path());
            if !glob.is_match(&below) {
                continue;
            }
            let modified = entry
                .metadata()
                .ok()
                .and_then(|meta| meta.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            found.push((modified, relative(&root, entry.path())));
        }
        if found.is_empty() {
            return Ok(ToolOutcome::done(
                true,
                &format!("No files match `{pattern}`."),
                None,
                Vec::new(),
            ));
        }
        found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let total = found.len();
        let mut out: String = found
            .iter()
            .take(MAX_FOUND)
            .map(|(_, path)| format!("{path}\n"))
            .collect();
        if total > MAX_FOUND {
            out.push_str(&format!(
                "\n({total} files match; the {MAX_FOUND} newest are shown.)\n"
            ));
        }
        Ok(ToolOutcome::done(true, &out, None, Vec::new()))
    })
    .await
}

pub(super) async fn search(ctx: &ToolContext, args: &Value) -> Result<ToolOutcome, String> {
    let space = workspace(ctx)?;
    let pattern = text(args, "pattern")?.to_owned();
    if pattern.is_empty() {
        return Err("The pattern is empty.".to_owned());
    }
    let target = space.resolve(optional_text(args, "path")?.unwrap_or("."))?;
    let include = match optional_text(args, "include")? {
        Some(include) => {
            let anchored = if include.contains('/') {
                include.to_owned()
            } else {
                format!("**/{include}")
            };
            Some(
                globset::GlobBuilder::new(&anchored)
                    .literal_separator(true)
                    .build()
                    .map_err(|error| {
                        format!("`{include}` is not a valid glob pattern: {}", error.kind())
                    })?
                    .compile_matcher(),
            )
        }
        None => None,
    };
    let matcher = RegexMatcherBuilder::new()
        .fixed_strings(!flag(args, "regex")?)
        .case_insensitive(!flag(args, "case_sensitive")?)
        .build(&pattern)
        .map_err(|error| format!("`{pattern}` is not a valid regular expression: {error}"))?;
    let cancel = ctx.cancel.clone();
    blocking(move || {
        if !target.real.exists() {
            return Err(format!("{} does not exist.", target.relative));
        }
        let root = space.real_root().to_path_buf();
        let mut searcher = SearcherBuilder::new()
            .binary_detection(BinaryDetection::quit(0))
            .line_number(true)
            .build();
        let mut out = String::new();
        let mut count = 0usize;
        let mut files = 0usize;
        'files: for entry in walker(&target.real, None).flatten() {
            if cancel.is_cancelled() {
                break;
            }
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let shown = relative(&root, entry.path());
            if include.as_ref().is_some_and(|include| !include.is_match(&shown)) {
                continue;
            }
            let before = count;
            let _ = searcher.search_path(
                &matcher,
                entry.path(),
                UTF8(|number, line| {
                    // Lines that only match across their end are not shown.
                    if matcher.find(line.as_bytes()).ok().flatten().is_none() {
                        return Ok(true);
                    }
                    count += 1;
                    let line = line.trim_end();
                    out.push_str(&format!("{shown}:{number}: "));
                    if line.chars().count() > 300 {
                        out.extend(line.chars().take(300));
                        out.push('…');
                    } else {
                        out.push_str(line);
                    }
                    out.push('\n');
                    Ok(count < MAX_MATCHES)
                }),
            );
            if count > before {
                files += 1;
            }
            if count >= MAX_MATCHES {
                out.push_str(&format!(
                    "\n(Stopped at {MAX_MATCHES} matches. Narrow the pattern or the path to see the rest.)\n"
                ));
                break 'files;
            }
        }
        if count == 0 {
            out = format!("No matches for `{pattern}`.");
        } else if count < MAX_MATCHES {
            out.push_str(&format!(
                "\n({count} match{} in {files} file{}.)\n",
                if count == 1 { "" } else { "es" },
                if files == 1 { "" } else { "s" }
            ));
        }
        Ok(ToolOutcome::done(true, &out, None, Vec::new()))
    })
    .await
}

/// Write `content` to `file`, creating folders, and tell the IDE.
async fn store(ctx: &ToolContext, file: &Resolved, content: String) -> Result<(), String> {
    let (real, shown) = (file.real.clone(), file.relative.clone());
    ctx.keep(file).await;
    blocking(move || {
        if let Some(parent) = real.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| describe(&error, "create the folder of", &shown))?;
        }
        std::fs::write(&real, content).map_err(|error| describe(&error, "write", &shown))
    })
    .await?;
    ctx.host
        .files_changed(std::slice::from_ref(&file.ide))
        .await;
    Ok(())
}

fn change_report(verb: &str, file: &Resolved, diff: Option<&String>) -> String {
    match diff {
        Some(diff) => {
            let (added, removed) = diff_stats(diff);
            format!("{verb} {} (+{added} −{removed}).", file.relative)
        }
        None => format!(
            "{} already has this content; nothing changed.",
            file.relative
        ),
    }
}

fn ide_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub(super) async fn write_file(ctx: &ToolContext, args: &Value) -> Result<ToolOutcome, String> {
    let file = workspace(ctx)?.resolve(text(args, "path")?)?;
    let content = text(args, "content")?.to_owned();
    if file.real.is_dir() {
        return Err(format!("{} is a directory.", file.relative));
    }
    let existed = file.real.exists();
    let old = if existed {
        current_text(ctx, &file)
            .await
            .map(|(text, _)| text)
            .unwrap_or_default()
    } else {
        String::new()
    };
    let diff = unified_diff(&file.relative, &old, &content);
    if diff.is_some() || !existed {
        store(ctx, &file, content.clone()).await?;
    }
    let report = if existed {
        change_report("Wrote", &file, diff.as_ref())
    } else {
        format!(
            "Created {} ({} lines).",
            file.relative,
            content.lines().count()
        )
    };
    Ok(ToolOutcome::done(
        true,
        &report,
        diff,
        vec![ide_path(&file.ide)],
    ))
}

pub(super) async fn edit_file(ctx: &ToolContext, args: &Value) -> Result<ToolOutcome, String> {
    let file = workspace(ctx)?.resolve(text(args, "path")?)?;
    let old_string = text(args, "old_string")?.replace("\r\n", "\n");
    let new_string = text(args, "new_string")?.replace("\r\n", "\n");
    let replace_all = flag(args, "replace_all")?;
    if old_string.is_empty() {
        return Err("old_string is empty. To create a file use write_file.".to_owned());
    }
    if old_string == new_string {
        return Err(
            "old_string and new_string are the same; there is nothing to change.".to_owned(),
        );
    }
    let (original, from_disk) = current_text(ctx, &file).await?;
    // Files with Windows line endings keep them; the model sees and sends `\n`.
    let crlf = from_disk && original.contains("\r\n");
    let current = if crlf {
        original.replace("\r\n", "\n")
    } else {
        original
    };
    let matches = current.matches(&old_string).count();
    if matches == 0 {
        return Err(format!(
            "old_string was not found in {}. It must match the file exactly, including \
             indentation; read the file again, it may have changed.",
            file.relative
        ));
    }
    if matches > 1 && !replace_all {
        return Err(format!(
            "old_string matches {matches} places in {}. Include more of the surrounding lines \
             to make it unique, or set replace_all to change them all.",
            file.relative
        ));
    }
    let updated = if replace_all {
        current.replace(&old_string, &new_string)
    } else {
        current.replacen(&old_string, &new_string, 1)
    };
    let diff = unified_diff(&file.relative, &current, &updated);
    let on_disk = if crlf {
        updated.replace('\n', "\r\n")
    } else {
        updated
    };
    store(ctx, &file, on_disk).await?;
    let mut report = change_report("Edited", &file, diff.as_ref());
    if matches > 1 {
        report.push_str(&format!(" {matches} places were changed."));
    }
    Ok(ToolOutcome::done(
        true,
        &report,
        diff,
        vec![ide_path(&file.ide)],
    ))
}

pub(super) async fn delete_file(ctx: &ToolContext, args: &Value) -> Result<ToolOutcome, String> {
    let file = workspace(ctx)?.resolve(text(args, "path")?)?;
    if file.relative == "." {
        return Err("The workspace folder itself cannot be deleted.".to_owned());
    }
    let (real, shown) = (file.real.clone(), file.relative.clone());
    ctx.keep(&file).await;
    blocking(move || {
        let meta =
            std::fs::symlink_metadata(&real).map_err(|error| describe(&error, "delete", &shown))?;
        if meta.is_dir() {
            return Err(format!(
                "{shown} is a directory. delete_file removes single files; delete its files one \
                 by one or use run_command."
            ));
        }
        std::fs::remove_file(&real).map_err(|error| describe(&error, "delete", &shown))
    })
    .await?;
    ctx.host
        .files_changed(std::slice::from_ref(&file.ide))
        .await;
    Ok(ToolOutcome::done(
        true,
        &format!("Deleted {}.", file.relative),
        None,
        vec![ide_path(&file.ide)],
    ))
}

pub(super) async fn move_file(ctx: &ToolContext, args: &Value) -> Result<ToolOutcome, String> {
    let space = workspace(ctx)?;
    let from = space.resolve(text(args, "from")?)?;
    let to = space.resolve(text(args, "to")?)?;
    if from.relative == "." {
        return Err("The workspace folder itself cannot be moved.".to_owned());
    }
    let (source, target): (PathBuf, PathBuf) = (from.real.clone(), to.real.clone());
    let (shown_from, shown_to) = (from.relative.clone(), to.relative.clone());
    if from.real.is_file() && !to.real.exists() {
        ctx.keep(&from).await;
        ctx.keep(&to).await;
    }
    blocking(move || {
        if !source.exists() {
            return Err(format!("{shown_from} does not exist."));
        }
        if target.exists() {
            return Err(format!(
                "{shown_to} already exists. Choose another name or delete it first."
            ));
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| describe(&error, "create the folder of", &shown_to))?;
        }
        std::fs::rename(&source, &target).map_err(|error| describe(&error, "move", &shown_from))
    })
    .await?;
    ctx.host
        .files_changed(&[from.ide.clone(), to.ide.clone()])
        .await;
    Ok(ToolOutcome::done(
        true,
        &format!("Moved {} to {}.", from.relative, to.relative),
        None,
        vec![ide_path(&from.ide), ide_path(&to.ide)],
    ))
}
