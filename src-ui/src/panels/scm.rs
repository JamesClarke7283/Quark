// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Source control: what changed, staging, committing, branches and history.

use std::future::Future;

use leptos::prelude::*;
use quark_protocol::{
    ai::AiCommitRequest,
    git::{CommitOptions, DiffTarget, GitChange, GitCommit, GitFileStatus, GitOutput},
};
use quark_ui_kit::{
    prelude::*,
    ui::{
        dialog::{confirm, prompt},
        field::TextArea,
        misc::Section,
    },
    util::{file_name, format_ago, plural, spawn},
};

/// The colour of a change's letter.
fn tone(change: GitChange) -> &'static str {
    match change {
        GitChange::Added => "text-git-added",
        GitChange::Untracked => "text-git-untracked",
        GitChange::Modified | GitChange::TypeChanged => "text-git-modified",
        GitChange::Deleted => "text-git-deleted",
        GitChange::Renamed | GitChange::Copied => "text-git-renamed",
        GitChange::Conflicted => "text-git-conflict",
    }
}

/// Run a Git action: show that it is in progress, report a failure, and
/// bring the status up to date afterwards.
fn act<F>(
    app: App,
    busy: RwSignal<Option<&'static str>>,
    label: &'static str,
    context: &'static str,
    action: F,
) where
    F: Future<Output = quark_protocol::Result<()>> + 'static,
{
    if busy.get_untracked().is_some() {
        return;
    }
    busy.set(Some(label));
    spawn(async move {
        if let Err(error) = action.await {
            app.error(context, &error);
        }
        busy.set(None);
        app.refresh_git();
    });
}

/// Delete a local branch, after asking. Git refuses when the branch has
/// commits that are nowhere else; the user is then asked once more whether
/// to delete it all the same.
fn delete_branch(app: App, busy: RwSignal<Option<&'static str>>, name: String) {
    let asked = name.clone();
    confirm(
        app,
        format!("Delete the branch {name}?"),
        "The branch is removed from this repository. Its commits stay reachable from other branches that contain them.",
        "Delete branch",
        true,
        move || {
            let name = asked.clone();
            if busy.get_untracked().is_some() {
                return;
            }
            busy.set(Some("Deleting branch"));
            spawn(async move {
                let outcome = api::git_delete_branch(&name, false).await;
                busy.set(None);
                app.refresh_git();
                let Err(error) = outcome else {
                    return app.success(format!("Deleted the branch {name}."));
                };
                let forced = name.clone();
                confirm(
                    app,
                    format!("{name} is not fully merged"),
                    format!(
                        "{} Delete it anyway? Commits that are only on this branch will be lost.",
                        error.message
                    ),
                    "Delete anyway",
                    true,
                    move || {
                        let name = forced.clone();
                        act(
                            app,
                            busy,
                            "Deleting branch",
                            "Could not delete the branch",
                            async move { api::git_delete_branch(&name, true).await },
                        );
                    },
                );
            });
        },
    );
}

/// Ask before throwing changes away, unless the user turned the question
/// off in the settings.
fn confirm_discard(
    app: App,
    title: String,
    message: String,
    label: &'static str,
    discard: impl Fn() + Send + Sync + 'static,
) {
    if app
        .settings
        .with_untracked(|settings| settings.git.confirm_discard)
    {
        confirm(app, title, message, label, true, discard);
    } else {
        discard();
    }
}

/// Report what `git fetch`, `pull` or `push` printed.
fn report(
    app: App,
    done: &str,
    failed: &str,
    output: quark_protocol::Result<GitOutput>,
) -> quark_protocol::Result<()> {
    let output = output?;
    let last = output
        .output
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_owned();
    if output.ok {
        app.toast(Toast::success(if last.is_empty() {
            done.to_owned()
        } else {
            format!("{done} {last}")
        }));
    } else {
        app.toast(Toast::error(format!("{failed} {}", output.output.trim())).sticky());
    }
    Ok(())
}

#[component]
pub fn SourceControl() -> impl IntoView {
    let app = use_app();
    let message = RwSignal::new(String::new());
    let busy = RwSignal::new(None::<&'static str>);
    let staged_open = RwSignal::new(true);
    let changes_open = RwSignal::new(true);
    let history_open = RwSignal::new(false);
    let history = RwSignal::new(Vec::<GitCommit>::new());
    let expanded = RwSignal::new(None::<String>);
    let commit_files = RwSignal::new(Vec::<GitFileStatus>::new());

    let is_repo = Memo::new(move |_| app.git.with(|git| git.is_repo));
    let staged = Memo::new(move |_| {
        app.git.with(|git| {
            git.files
                .iter()
                .filter(|file| file.staged.is_some())
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let changes = Memo::new(move |_| {
        app.git.with(|git| {
            git.files
                .iter()
                .filter(|file| file.unstaged.is_some())
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let head = Memo::new(move |_| app.git.with(|git| git.head.clone()));

    // The history follows the branch's tip while it is on show.
    Effect::new(move |_| {
        head.track();
        if !history_open.get() || !is_repo.get() {
            return;
        }
        spawn(async move {
            match api::git_log(0, 40, None).await {
                Ok(commits) => history.set(commits),
                Err(error) => log::warn!("Could not read the history: {error}"),
            }
        });
    });

    let commit = move |amend: bool, all: bool| {
        let text = message.get_untracked();
        if text.trim().is_empty() && !amend {
            app.toast(Toast::warning(
                "Write a commit message first, or have one written: the sparkle in the message box.",
            ));
            return;
        }
        let sign_off = app
            .settings
            .with_untracked(|settings| settings.git.sign_off);
        act(app, busy, "Committing", "Could not commit", async move {
            let options = CommitOptions {
                message: text,
                amend,
                all,
                sign_off,
            };
            let made = api::git_commit(&options).await?;
            message.set(String::new());
            app.success(format!(
                "Committed {} \u{201c}{}\u{201d}",
                made.short_id, made.summary
            ));
            Ok(())
        });
    };
    // The message written by the assistant's model, from what the commit
    // would record. A second press while it writes stops it.
    let assistant = crate::assistant::use_assistant();
    let writing = RwSignal::new(false);
    let write_message = move || {
        if writing.get_untracked() {
            spawn(async move {
                _ = api::ai_commit_message_cancel().await;
            });
            return;
        }
        let Some((provider, model)) = untrack(|| assistant.selection(app)) else {
            app.toast(Toast::warning(
                "Add a provider first, in Settings under Providers: the assistant's model writes the message.",
            ));
            return;
        };
        let request = AiCommitRequest {
            provider_id: provider.id,
            model: model.id,
        };
        let before = message.get_untracked();
        writing.set(true);
        spawn(async move {
            let outcome = api::ai_commit_message(&request).await;
            writing.set(false);
            match outcome {
                Ok(written) => message.update(|text| {
                    // What was typed while the model wrote is the user's:
                    // the message goes below it rather than over it.
                    if *text == before || text.trim().is_empty() {
                        *text = written;
                    } else {
                        *text = format!("{}\n\n{written}", text.trim_end());
                    }
                }),
                Err(error) => app.error("Could not write the commit message", &error),
            }
        });
    };
    app.register_scoped([Command::new(
        "git.writeMessage",
        "Source control",
        "Write the commit message from the changes",
        write_message,
    )
    .icon("auto_awesome")]);

    let commit_keys = Callback::new(move |event: web_sys::KeyboardEvent| {
        if event.key() == "Enter" && (event.ctrl_key() || event.meta_key()) {
            event.prevent_default();
            commit(false, staged.with_untracked(Vec::is_empty));
        }
    });
    let commit_menu = move |event: web_sys::MouseEvent| {
        open_menu_for(
            app,
            &event,
            vec![
                MenuItem::action("Commit staged changes", move || commit(false, false))
                    .icon("check"),
                MenuItem::action("Commit all changes", move || commit(false, true))
                    .icon("done_all"),
                MenuItem::action("Amend the last commit", move || commit(true, false)).icon("edit"),
            ],
        );
    };
    let commit_label = Signal::derive(move || match busy.get() {
        Some(label) => format!("{label}\u{2026}"),
        None if staged.with(Vec::is_empty) && !changes.with(Vec::is_empty) => {
            "Commit all".to_owned()
        }
        None => "Commit".to_owned(),
    });
    let nothing_to_commit = Signal::derive(move || {
        busy.get().is_some() || (staged.with(Vec::is_empty) && changes.with(Vec::is_empty))
    });

    let branch_menu = move |event: web_sys::MouseEvent| {
        let (x, y) = (
            f64::from(event.client_x()),
            f64::from(event.client_y()) + 12.0,
        );
        spawn(async move {
            let branches = match api::git_branches().await {
                Ok(branches) => branches,
                Err(error) => return app.error("Could not list the branches", &error),
            };
            let mut items = vec![
                MenuItem::action("Create branch\u{2026}", move || {
                    prompt(
                        app,
                        "Create branch",
                        "Branch name",
                        "",
                        "Create and switch",
                        None,
                        move |name| {
                            let name = name.trim().to_owned();
                            if !name.is_empty() {
                                act(
                                    app,
                                    busy,
                                    "Creating branch",
                                    "Could not create the branch",
                                    async move { api::git_create_branch(&name, true).await },
                                );
                            }
                        },
                    );
                })
                .icon("add"),
                MenuItem::label("Switch to"),
            ];
            let local: Vec<_> = branches
                .into_iter()
                .filter(|branch| !branch.is_remote)
                .take(40)
                .collect();
            for branch in &local {
                let name = branch.name.clone();
                items.push(
                    MenuItem::action(branch.name.clone(), move || {
                        let name = name.clone();
                        act(
                            app,
                            busy,
                            "Switching branch",
                            "Could not switch branch",
                            async move { api::git_checkout(&name).await },
                        );
                    })
                    .checked(branch.is_current),
                );
            }
            // Any branch but the one that is checked out can be deleted.
            let others: Vec<String> = local
                .iter()
                .filter(|branch| !branch.is_current)
                .map(|branch| branch.name.clone())
                .collect();
            if !others.is_empty() {
                items.push(MenuItem::Separator);
                items.push(
                    MenuItem::action("Delete a branch\u{2026}", move || {
                        let items = others
                            .iter()
                            .map(|name| {
                                let name = name.clone();
                                MenuItem::action(name.clone(), move || {
                                    delete_branch(app, busy, name.clone())
                                })
                                .icon("delete")
                            })
                            .collect();
                        open_menu_at(app, x, y, items);
                    })
                    .icon("delete"),
                );
            }
            open_menu_at(app, x, y, items);
        });
    };
    let more_menu = move |event: web_sys::MouseEvent| {
        open_menu_for(
            app,
            &event,
            vec![
                MenuItem::action("Fetch", move || {
                    act(app, busy, "Fetching", "Could not fetch", async move {
                        report(app, "Fetched.", "Fetching failed.", api::git_fetch().await)
                    });
                })
                .icon("cloud_download"),
                MenuItem::action("Stash changes", move || {
                    act(app, busy, "Stashing", "Could not stash", async move {
                        api::git_stash(None, true).await
                    });
                })
                .icon("inventory_2"),
                MenuItem::action("Restore stashed changes", move || {
                    act(
                        app,
                        busy,
                        "Restoring",
                        "Could not restore the stash",
                        async move { api::git_stash_pop().await },
                    );
                })
                .icon("unarchive"),
                MenuItem::action("Refresh", move || app.refresh_git()).icon("refresh"),
            ],
        );
    };

    view! {
        <PanelHeader title="Source control">
            <Show when=move || busy.get().is_some()>
                <Spinner class="mr-1 text-primary" />
            </Show>
            <IconButton icon="more_horiz" label="More actions" small=true on_click=more_menu />
        </PanelHeader>
        <Show
            when=move || is_repo.get()
            fallback=move || {
                view! {
                    <EmptyState
                        icon="account_tree"
                        title="Not a Git repository"
                        hint="Put this folder under version control to track changes, commit and branch."
                    >
                        <Button
                            label="Initialise repository"
                            kind=ButtonKind::Filled
                            icon="add"
                            on_click=move |_| {
                                act(app, busy, "Initialising", "Could not initialise the repository", async move { api::git_init().await });
                            }
                        />
                    </EmptyState>
                }
            }
        >
            <div class="flex flex-none items-center gap-1 px-2 pb-2">
                <button type="button" class="chip state min-w-0" data-tip="Switch or create a branch" on:click=branch_menu>
                    <span class="icon text-[1.0625rem]" aria-hidden="true">"account_tree"</span>
                    <span class="truncate">
                        {move || app.git.with(|git| git.branch.clone().unwrap_or_else(|| "Detached".to_owned()))}
                    </span>
                </button>
                <span class="flex-1"></span>
                <button
                    type="button"
                    class="chip state"
                    data-tip="Pull from the remote"
                    on:click=move |_| {
                        act(app, busy, "Pulling", "Could not pull", async move {
                            report(app, "Pulled.", "Pulling failed.", api::git_pull().await)
                        });
                    }
                >
                    <span class="icon text-[1.0625rem]" aria-hidden="true">"arrow_downward"</span>
                    <span class="tabular-nums">{move || app.git.with(|git| git.behind)}</span>
                </button>
                <button
                    type="button"
                    class="chip state"
                    data-tip="Push to the remote"
                    on:click=move |_| {
                        act(app, busy, "Pushing", "Could not push", async move {
                            report(app, "Pushed.", "Pushing failed.", api::git_push().await)
                        });
                    }
                >
                    <span class="icon text-[1.0625rem]" aria-hidden="true">"arrow_upward"</span>
                    <span class="tabular-nums">{move || app.git.with(|git| git.ahead)}</span>
                </button>
            </div>
            {move || {
                app.git
                    .with(|git| git.operation.clone())
                    .map(|operation| {
                        view! {
                            <p class="mx-2 mb-2 rounded-md bg-tertiary-container px-3 py-2 text-xs text-on-tertiary-container">
                                {format!("A {operation} is in progress. Resolve the conflicts, stage the files and commit.")}
                            </p>
                        }
                    })
            }}
            <div class="flex flex-none flex-col gap-2 px-2 pb-3">
                <TextArea value=message placeholder="Commit message" label="Commit message" min_rows=2 max_rows=8 on_keydown=commit_keys>
                    <button
                        type="button"
                        class="icon-btn icon-btn-sm ripple -mr-1.5 -mt-1 flex-none self-start text-primary"
                        aria-label=move || {
                            if writing.get() { "Stop writing the message" } else { "Write the message from the changes" }
                        }
                        data-tip=move || {
                            if writing.get() { "Stop writing the message" } else { "Write the message from the changes" }
                        }
                        data-writing=move || writing.get().then_some("")
                        disabled=move || !writing.get() && staged.with(Vec::is_empty) && changes.with(Vec::is_empty)
                        on:click=move |_| write_message()
                    >
                        {move || {
                            if writing.get() {
                                view! { <Quarks class="size-4" /> }.into_any()
                            } else {
                                view! { <span class="icon text-[1.125rem]" aria-hidden="true">"auto_awesome"</span> }.into_any()
                            }
                        }}
                    </button>
                </TextArea>
                <div class="flex items-stretch gap-0.5">
                    <Button
                        label=commit_label
                        kind=ButtonKind::Filled
                        icon="check"
                        class="flex-1 rounded-r-sm"
                        disabled=nothing_to_commit
                        tip="Commit (Ctrl+Enter)"
                        on_click=move |_| commit(false, staged.with_untracked(Vec::is_empty))
                    />
                    <button
                        type="button"
                        class="btn btn-filled w-9 rounded-l-sm px-0"
                        aria-label="More ways to commit"
                        data-tip="More ways to commit"
                        on:click=commit_menu
                    >
                        <span class="icon text-[1.25rem]" aria-hidden="true">"arrow_drop_down"</span>
                    </button>
                </div>
            </div>
            <div class="min-h-0 flex-1 overflow-y-auto px-1.5 pb-2">
                <Show when=move || !staged.with(Vec::is_empty)>
                    <Section
                        title="Staged changes"
                        count=Signal::derive(move || Some(staged.with(Vec::len)))
                        open=staged_open
                        actions=std::sync::Arc::new(move || {
                            view! {
                                <IconButton
                                    icon="remove"
                                    label="Unstage all"
                                    small=true
                                    on_click=move |_| act(app, busy, "Unstaging", "Could not unstage", async move { api::git_unstage_all().await })
                                />
                            }
                                .into_any()
                        })
                    >
                        <For each=move || staged.get() key=|file| (file.path.clone(), file.staged) let:file>
                            <FileRow file=file staged=true busy=busy />
                        </For>
                    </Section>
                </Show>
                <Section
                    title="Changes"
                    count=Signal::derive(move || Some(changes.with(Vec::len)))
                    open=changes_open
                    actions=std::sync::Arc::new(move || {
                        view! {
                            <IconButton
                                icon="undo"
                                label="Discard all changes"
                                small=true
                                on_click=move |_| {
                                    let paths: Vec<String> = changes.with_untracked(|files| files.iter().map(|file| file.path.clone()).collect());
                                    if paths.is_empty() {
                                        return;
                                    }
                                    confirm_discard(
                                        app,
                                        "Discard all changes?".to_owned(),
                                        format!("{} will lose their changes. This cannot be undone.", plural(paths.len(), "file", "files")),
                                        "Discard all",
                                        move || {
                                            let paths = paths.clone();
                                            act(app, busy, "Discarding", "Could not discard the changes", async move { api::git_discard(&paths).await });
                                        },
                                    );
                                }
                            />
                            <IconButton
                                icon="add"
                                label="Stage all"
                                small=true
                                on_click=move |_| act(app, busy, "Staging", "Could not stage", async move { api::git_stage_all().await })
                            />
                        }
                            .into_any()
                    })
                >
                    <Show
                        when=move || !changes.with(Vec::is_empty)
                        fallback=|| view! { <p class="px-3 py-2 text-xs text-on-surface-variant">"The working tree is clean."</p> }
                    >
                        <For each=move || changes.get() key=|file| (file.path.clone(), file.unstaged) let:file>
                            <FileRow file=file staged=false busy=busy />
                        </For>
                    </Show>
                </Section>
                <Section title="History" open=history_open>
                    <Show
                        when=move || !history.with(Vec::is_empty)
                        fallback=|| view! { <p class="px-3 py-2 text-xs text-on-surface-variant">"No commits yet."</p> }
                    >
                        <For each=move || history.get() key=|commit| commit.id.clone() let:commit>
                            <CommitRow commit=commit expanded=expanded files=commit_files />
                        </For>
                    </Show>
                </Section>
            </div>
        </Show>
    }
}

#[component]
fn FileRow(
    file: GitFileStatus,
    staged: bool,
    busy: RwSignal<Option<&'static str>>,
) -> impl IntoView {
    let app = use_app();
    let change = if staged { file.staged } else { file.unstaged }.unwrap_or(GitChange::Modified);
    let name = file_name(&file.rel_path).to_owned();
    let dir = file
        .rel_path
        .strip_suffix(name.as_str())
        .unwrap_or("")
        .trim_end_matches('/')
        .to_owned();
    let target = if staged {
        DiffTarget::Staged
    } else {
        DiffTarget::Unstaged
    };
    let path = StoredValue::new(file.path.clone());
    let deleted = change == GitChange::Deleted;
    let open_diff = move |_| {
        app.open_tab(
            TabKind::Diff {
                path: path.get_value(),
                target,
            },
            true,
        );
    };
    let toggle = move |_| {
        let paths = vec![path.get_value()];
        if staged {
            act(app, busy, "Unstaging", "Could not unstage", async move {
                api::git_unstage(&paths).await
            });
        } else {
            act(app, busy, "Staging", "Could not stage", async move {
                api::git_stage(&paths).await
            });
        }
    };
    let discard = move |_| {
        let name = file_name(&path.get_value()).to_owned();
        confirm_discard(
            app,
            format!("Discard the changes to {name}?"),
            "The file goes back to its last committed state. This cannot be undone.".to_owned(),
            "Discard changes",
            move || {
                let paths = vec![path.get_value()];
                act(
                    app,
                    busy,
                    "Discarding",
                    "Could not discard the changes",
                    async move { api::git_discard(&paths).await },
                );
            },
        );
    };
    view! {
        <div class="group row state relative cursor-pointer pr-1" on:click=open_diff data-tip=format!("{} \u{2013} {}", file.rel_path, change.label())>
            <FileBadge path=file.path.clone() />
            <span class="min-w-0 truncate" class:line-through=deleted>{name}</span>
            <span class="min-w-0 flex-1 truncate text-xs text-on-surface-variant">{dir}</span>
            <span class="flex flex-none items-center opacity-0 transition-opacity group-hover:opacity-100 group-focus-within:opacity-100">
                <Show when=move || !deleted>
                    <IconButton
                        icon="open_in_new"
                        label="Open file"
                        small=true
                        on_click=move |event: web_sys::MouseEvent| {
                            event.stop_propagation();
                            app.open_file(path.get_value(), None);
                        }
                    />
                </Show>
                <Show when=move || !staged>
                    <IconButton
                        icon="undo"
                        label="Discard changes"
                        small=true
                        on_click=move |event: web_sys::MouseEvent| {
                            event.stop_propagation();
                            discard(());
                        }
                    />
                </Show>
                <IconButton
                    icon=if staged { "remove" } else { "add" }
                    label=if staged { "Unstage" } else { "Stage" }
                    small=true
                    on_click=move |event: web_sys::MouseEvent| {
                        event.stop_propagation();
                        toggle(());
                    }
                />
            </span>
            <span class=format!("w-4 flex-none text-center text-xs font-[680] {}", tone(change))>{change.letter()}</span>
        </div>
    }
}

#[component]
fn CommitRow(
    commit: GitCommit,
    expanded: RwSignal<Option<String>>,
    files: RwSignal<Vec<GitFileStatus>>,
) -> impl IntoView {
    let app = use_app();
    let id = StoredValue::new(commit.id.clone());
    let short = StoredValue::new(commit.short_id.clone());
    let is_open =
        Memo::new(move |_| expanded.with(|open| open.as_deref() == Some(id.get_value().as_str())));
    let toggle = move |_| {
        if is_open.get_untracked() {
            expanded.set(None);
            return;
        }
        expanded.set(Some(id.get_value()));
        files.set(Vec::new());
        spawn(async move {
            match api::git_commit_files(&id.get_value()).await {
                Ok(changed) => {
                    if expanded
                        .with_untracked(|open| open.as_deref() == Some(id.get_value().as_str()))
                    {
                        files.set(changed);
                    }
                }
                Err(error) => app.error("Could not read the commit", &error),
            }
        });
    };
    let refs = commit.refs.clone();
    view! {
        <button type="button" class="row state h-auto w-full flex-col items-stretch gap-0 py-1.5 text-left" on:click=toggle>
            <span class="flex min-w-0 items-center gap-1.5">
                <span class="min-w-0 flex-1 truncate">{commit.summary.clone()}</span>
                {refs
                    .into_iter()
                    .take(2)
                    .map(|name| view! { <span class="badge bg-secondary-container text-on-secondary-container">{name}</span> })
                    .collect_view()}
            </span>
            <span class="flex min-w-0 items-center gap-1.5 text-xs text-on-surface-variant">
                <span class="truncate">{commit.author.clone()}</span>
                <span class="flex-1"></span>
                <span class="flex-none">{format_ago(commit.time_ms as i64)}</span>
                <span class="flex-none font-mono">{commit.short_id.clone()}</span>
            </span>
        </button>
        <Show when=move || is_open.get()>
            <div class="mb-1 ml-3 border-l-2 border-outline-variant pl-1">
                <For each=move || files.get() key=|file| file.rel_path.clone() let:file>
                    {
                        let change = file.staged.or(file.unstaged).unwrap_or(GitChange::Modified);
                        let rel_path = file.rel_path.clone();
                        view! {
                            <button
                                type="button"
                                class="row state w-full text-left"
                                on:click=move |_| {
                                    app.open_tab(
                                        TabKind::CommitDiff {
                                            commit: id.get_value(),
                                            short_id: short.get_value(),
                                            rel_path: rel_path.clone(),
                                        },
                                        true,
                                    );
                                }
                            >
                                <FileBadge path=file.rel_path.clone() />
                                <span class="min-w-0 flex-1 truncate text-sm">{file.rel_path.clone()}</span>
                                <span class=format!("w-4 flex-none text-center text-xs font-[680] {}", tone(change))>{change.letter()}</span>
                            </button>
                        }
                    }
                </For>
            </div>
        </Show>
    }
}
