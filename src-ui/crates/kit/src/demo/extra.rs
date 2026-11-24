// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The demo backend's answers for source control history and diffs.

use quark_protocol::{
    Result,
    git::{
        DiffHunk, DiffLine, DiffLineKind, FileDiff, GitBranch, GitChange, GitCommit, GitFileStatus, GitOutput,
    },
};
use serde::Serialize;
use serde_json::Value;

use super::data;

fn ok<T: Serialize>(value: T) -> Option<Result<Value>> {
    Some(serde_json::to_value(value).map_err(|error| quark_protocol::Error::other(error.to_string())))
}

fn text(args: &Value, key: &str) -> String {
    args.get(key).and_then(Value::as_str).unwrap_or("").to_owned()
}

/// The demo file at an absolute or workspace-relative path.
fn file(path: &str) -> Option<(&'static str, &'static str)> {
    let relative = path.strip_prefix(data::ROOT).unwrap_or(path).trim_start_matches('/');
    data::FILES.iter().copied().find(|(name, _)| *name == relative)
}

/// What the file looked like before the demo's uncommitted changes.
fn before(relative: &str, now: &str) -> String {
    let lines: Vec<&str> = now.lines().collect();
    let mut old: Vec<String> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        match relative {
            "src/main.rs" if (20..23).contains(&index) => {
                if index == 20 {
                    old.push("    // TODO: work out the charge from the quarks".to_owned());
                }
            }
            "src/main.rs" if (37..41).contains(&index) => {}
            "README.md" if index == 2 => old.push("A toy model of hadrons.".to_owned()),
            "scripts/plot.py" | "web/app.tsx" => {}
            _ => old.push((*line).to_owned()),
        }
    }
    let mut text = old.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    text
}

/// A line diff of two small texts with three lines of context.
fn diff(path: &str, relative: &str, old_text: &str, new_text: &str) -> FileDiff {
    let old: Vec<&str> = old_text.lines().collect();
    let new: Vec<&str> = new_text.lines().collect();
    // Longest common subsequence, by the textbook table.
    let mut table = vec![vec![0u32; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            table[i][j] = if old[i] == new[j] { table[i + 1][j + 1] + 1 } else { table[i + 1][j].max(table[i][j + 1]) };
        }
    }
    let mut lines: Vec<DiffLine> = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() && old[i] == new[j] {
            lines.push(DiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(i as u32 + 1),
                new_line: Some(j as u32 + 1),
                text: new[j].to_owned(),
            });
            i += 1;
            j += 1;
        } else if i < old.len() && (j == new.len() || table[i + 1][j] >= table[i][j + 1]) {
            lines.push(DiffLine { kind: DiffLineKind::Removed, old_line: Some(i as u32 + 1), new_line: None, text: old[i].to_owned() });
            i += 1;
        } else {
            lines.push(DiffLine { kind: DiffLineKind::Added, old_line: None, new_line: Some(j as u32 + 1), text: new[j].to_owned() });
            j += 1;
        }
    }
    let changed: Vec<usize> = lines.iter().enumerate().filter(|(_, line)| line.kind != DiffLineKind::Context).map(|(at, _)| at).collect();
    let mut hunks: Vec<DiffHunk> = Vec::new();
    let mut at = 0;
    while at < changed.len() {
        let start = changed[at].saturating_sub(3);
        let mut end = changed[at];
        while at + 1 < changed.len() && changed[at + 1] <= end + 7 {
            at += 1;
            end = changed[at];
        }
        at += 1;
        let slice = &lines[start..(end + 4).min(lines.len())];
        let count = |kind: DiffLineKind| slice.iter().filter(|line| line.kind != kind).count() as u32;
        hunks.push(DiffHunk {
            old_start: slice.iter().find_map(|line| line.old_line).unwrap_or(0),
            old_lines: count(DiffLineKind::Added),
            new_start: slice.iter().find_map(|line| line.new_line).unwrap_or(0),
            new_lines: count(DiffLineKind::Removed),
            header: String::new(),
            lines: slice.to_vec(),
        });
    }
    FileDiff {
        path: path.to_owned(),
        rel_path: relative.to_owned(),
        old_text: old_text.to_owned(),
        new_text: new_text.to_owned(),
        added: lines.iter().filter(|line| line.kind == DiffLineKind::Added).count() as u32,
        removed: lines.iter().filter(|line| line.kind == DiffLineKind::Removed).count() as u32,
        hunks,
        binary: false,
    }
}

fn commits() -> Vec<GitCommit> {
    let hour = 3_600_000.0;
    let now = js_sys::Date::now();
    let commit = |id: &str, summary: &str, author: &str, hours: f64, refs: &[&str]| GitCommit {
        id: format!("{id}0f4c2d8e1b7a9c3d5e6f"),
        short_id: id.to_owned(),
        summary: summary.to_owned(),
        body: String::new(),
        author: author.to_owned(),
        email: String::new(),
        time_ms: (now - hours * hour) as u64,
        parents: Vec::new(),
        refs: refs.iter().map(|name| (*name).to_owned()).collect(),
    };
    vec![
        commit("3f9c2ab", "Give baryons a charge", "Ada Lovelace", 0.6, &["main"]),
        commit("b81d04e", "Plot the quark masses on a log scale", "Ada Lovelace", 5.0, &[]),
        commit("7a2e9c1", "Add the web viewer", "Grace Hopper", 27.0, &["origin/main"]),
        commit("e4c7f20", "Model the six quark flavours", "Ada Lovelace", 52.0, &[]),
        commit("19d3b6a", "Describe the project in the readme", "Grace Hopper", 170.0, &[]),
        commit("0c5aa11", "Start hadron", "Ada Lovelace", 900.0, &["v0.1.0"]),
    ]
}

pub fn handle(command: &str, args: &Value) -> Option<Result<Value>> {
    match command {
        "git_diff_file" => {
            let path = text(args, "path");
            let (relative, now) = file(&path)?;
            ok(diff(&path, relative, &before(relative, now), now))
        }
        "git_diff_commit_file" => {
            let relative = text(args, "rel_path");
            let (relative, now) = file(&relative)?;
            ok(diff(&format!("{}/{relative}", data::ROOT), relative, &before("src/main.rs", now), now))
        }
        "git_log" => ok(commits()),
        "git_commit_files" => ok(vec![
            GitFileStatus {
                rel_path: "src/main.rs".into(),
                path: format!("{}/src/main.rs", data::ROOT),
                old_rel_path: None,
                staged: Some(GitChange::Modified),
                unstaged: None,
            },
            GitFileStatus {
                rel_path: "README.md".into(),
                path: format!("{}/README.md", data::ROOT),
                old_rel_path: None,
                staged: Some(GitChange::Modified),
                unstaged: None,
            },
        ]),
        "git_branches" => {
            let branch = |name: &str, current: bool, remote: bool| GitBranch {
                name: name.to_owned(),
                is_current: current,
                is_remote: remote,
                upstream: None,
                head: None,
            };
            ok(vec![
                branch("main", true, false),
                branch("feature/mesons", false, false),
                branch("fix/charge-rounding", false, false),
                branch("origin/main", false, true),
            ])
        }
        "git_commit" => ok(commits().remove(0)),
        "git_fetch" | "git_pull" | "git_push" => ok(GitOutput { ok: true, output: "Everything up-to-date".into() }),
        "git_checkout" | "git_create_branch" | "git_delete_branch" | "git_stash" | "git_stash_pop" | "git_init" => ok(()),
        _ => None,
    }
}
