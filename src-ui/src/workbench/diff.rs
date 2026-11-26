// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! A read-only view of what changed in one file.

use leptos::prelude::*;
use quark_protocol::{
    Language,
    git::{DiffLineKind, DiffTarget, FileDiff},
};
use quark_syntax::{Token, escape_html, highlight, line_to_html};
use quark_ui_kit::{prelude::*, util::spawn};

/// Lines rendered at most; a diff beyond this is cut with a note.
const MAX_LINES: usize = 6000;

/// Which comparison a diff tab shows.
#[derive(Clone, PartialEq)]
pub enum DiffSource {
    /// The working tree or the index against what they are based on.
    Working { path: String, target: DiffTarget },
    /// One file of a commit against the commit's parent.
    Commit {
        commit: String,
        short_id: String,
        rel_path: String,
    },
}

/// The rows of a diff as HTML: hunks, line numbers of both sides, and the
/// text highlighted with the tokens of the side it belongs to.
fn rows_html(diff: &FileDiff) -> (String, bool) {
    let language = Language::from_path(&diff.rel_path);
    let old_tokens = highlight(language, &diff.old_text);
    let new_tokens = highlight(language, &diff.new_text);
    let no_tokens: Vec<Token> = Vec::new();
    let mut out = String::with_capacity(diff.new_text.len() * 2);
    let mut shown = 0;
    let number = |line: Option<u32>, out: &mut String| {
        out.push_str("<span class=\"diff-ln\">");
        if let Some(line) = line {
            out.push_str(&line.to_string());
        }
        out.push_str("</span>");
    };
    'hunks: for hunk in &diff.hunks {
        out.push_str("<div class=\"diff-hunk\">");
        // Git's own header already says where the hunk is; one is written
        // for diffs that come without.
        if hunk.header.trim_start().starts_with("@@") {
            escape_html(hunk.header.trim(), &mut out);
        } else {
            escape_html(
                format!(
                    "@@ \u{2212}{},{} +{},{} @@ {}",
                    hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines, hunk.header
                )
                .trim_end(),
                &mut out,
            );
        }
        out.push_str("</div>");
        for line in &hunk.lines {
            if shown == MAX_LINES {
                break 'hunks;
            }
            shown += 1;
            let (class, sign, tokens) = match line.kind {
                DiffLineKind::Added => (
                    "diff-row diff-add",
                    "+",
                    line.new_line
                        .and_then(|n| n.checked_sub(1))
                        .and_then(|i| new_tokens.get(i as usize)),
                ),
                DiffLineKind::Removed => (
                    "diff-row diff-del",
                    "\u{2212}",
                    line.old_line
                        .and_then(|n| n.checked_sub(1))
                        .and_then(|i| old_tokens.get(i as usize)),
                ),
                DiffLineKind::Context => (
                    "diff-row",
                    " ",
                    line.new_line
                        .and_then(|n| n.checked_sub(1))
                        .and_then(|i| new_tokens.get(i as usize)),
                ),
            };
            out.push_str("<div class=\"");
            out.push_str(class);
            out.push_str("\">");
            number(line.old_line, &mut out);
            number(line.new_line, &mut out);
            out.push_str("<span class=\"diff-sign\">");
            out.push_str(sign);
            out.push_str("</span><span class=\"diff-text\">");
            let text = line.text.trim_end_matches(['\n', '\r']);
            line_to_html(text, tokens.unwrap_or(&no_tokens), &mut out);
            out.push_str("</span></div>");
        }
    }
    let total: usize = diff.hunks.iter().map(|hunk| hunk.lines.len()).sum();
    (out, total > MAX_LINES)
}

#[component]
pub fn DiffView(source: DiffSource) -> impl IntoView {
    let app = use_app();
    let diff = RwSignal::new(None::<Result<FileDiff, String>>);
    let source = StoredValue::new(source);
    let ticket = StoredValue::new(0u64);
    let working = matches!(source.get_value(), DiffSource::Working { .. });

    // A working-tree diff follows the repository and the disk.
    Effect::new(move |_| {
        if working {
            app.git.track();
            app.fs_changed.track();
        }
        let my_ticket = ticket.get_value().wrapping_add(1);
        ticket.set_value(my_ticket);
        let request = source.get_value();
        spawn(async move {
            let loaded = match request {
                DiffSource::Working { path, target } => api::git_diff_file(&path, target).await,
                DiffSource::Commit {
                    commit, rel_path, ..
                } => api::git_diff_commit_file(&commit, &rel_path).await,
            };
            if ticket.try_get_value() == Some(my_ticket) {
                diff.try_set(Some(loaded.map_err(|error| error.message)));
            }
        });
    });

    let title = match source.get_value() {
        DiffSource::Working { target, .. } => match target {
            DiffTarget::Staged => "Staged changes".to_owned(),
            DiffTarget::Unstaged => "Changes not yet staged".to_owned(),
            DiffTarget::Head => "Changes since the last commit".to_owned(),
        },
        DiffSource::Commit { short_id, .. } => format!("Changes in commit {short_id}"),
    };
    let open_file = move |_| {
        if let DiffSource::Working { path, .. } = source.get_value() {
            app.open_file(path, None);
        }
    };

    view! {
        <div class="flex min-h-0 flex-1 flex-col">
            {move || match diff.get() {
                None => view! { <div class="grid flex-1 place-items-center"><Quarks /></div> }.into_any(),
                Some(Err(message)) => view! { <EmptyState icon="error" title="The changes could not be shown" hint=message /> }.into_any(),
                Some(Ok(file)) => {
                    let (rows, cut) = rows_html(&file);
                    let unchanged = file.hunks.is_empty() && !file.binary;
                    view! {
                        <header class="flex h-9 flex-none items-center gap-2 px-3 text-sm">
                            <FileBadge path=file.rel_path.clone() />
                            <span class="min-w-0 truncate font-[620]">{file.rel_path.clone()}</span>
                            <span class="text-xs text-on-surface-variant">{title.clone()}</span>
                            <span class="flex-1"></span>
                            <span class="badge bg-transparent text-git-added">{format!("+{}", file.added)}</span>
                            <span class="badge bg-transparent text-git-deleted">{format!("\u{2212}{}", file.removed)}</span>
                            <Show when=move || working>
                                <Button label="Open file" kind=ButtonKind::Text small=true icon="open_in_new" on_click=open_file />
                            </Show>
                        </header>
                        {if file.binary {
                            view! { <EmptyState icon="memory" title="Binary file" hint="Binary files are compared by content only; there is nothing to show line by line." /> }
                                .into_any()
                        } else if unchanged {
                            view! { <EmptyState icon="check_circle" title="No changes" hint="This file is the same on both sides." /> }.into_any()
                        } else {
                            view! {
                                <div class="selectable diff min-h-0 flex-1 overflow-auto pb-6" inner_html=rows></div>
                                {cut
                                    .then(|| {
                                        view! {
                                            <p class="flex-none px-3 py-2 text-xs text-on-surface-variant">
                                                {format!("Only the first {MAX_LINES} lines of this diff are shown.")}
                                            </p>
                                        }
                                    })}
                            }
                                .into_any()
                        }}
                    }
                        .into_any()
                }
            }}
        </div>
    }
}
