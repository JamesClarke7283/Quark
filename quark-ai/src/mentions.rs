// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What the user points at in a message: `@path` for a file or a folder of
//! the workspace, `$name` for a skill.
//!
//! The interface completes both as they are typed, but nothing depends on
//! that: a mention written by hand works the same, because it is found here,
//! in the text that was sent. What is found becomes an attachment of the
//! message, so the model receives the file, the folder's listing or the
//! skill's instructions along with the user's words.

use std::path::{Path, PathBuf};

use quark_protocol::ai::AiAttachment;

use crate::{
    skills::{self, Skill},
    tools::path::Workspace,
};

/// The most files and folders one message can bring along by mention.
const MAX_MENTIONS: usize = 24;
/// What may end a sentence or close a bracket after a mention without being
/// part of it.
const TRAILING: [char; 13] = [
    '.', ',', ';', ':', '!', '?', ')', ']', '}', '>', '"', '\'', '`',
];

/// Whether a mention can start after `before`: at the beginning of the text,
/// after white space or after an opening bracket or quote. That keeps
/// `name@example.com` and `price$5` out.
fn can_start(before: Option<char>) -> bool {
    before
        .is_none_or(|c| c.is_whitespace() || matches!(c, '(' | '[' | '{' | '<' | '"' | '\'' | '`'))
}

/// The existing file or folder `typed` names, if any. A line reference after
/// the path (`src/main.rs:12`, `src/main.rs:12-40`) and punctuation that
/// belongs to the sentence are left off.
fn existing(space: &Workspace, typed: &str) -> Option<(PathBuf, bool)> {
    let lookup = |candidate: &str| {
        let candidate = candidate.trim_end_matches('/');
        if candidate.is_empty() {
            return None;
        }
        let resolved = space.resolve(candidate).ok()?;
        let meta = std::fs::metadata(&resolved.real).ok()?;
        Some((resolved.ide, meta.is_dir()))
    };
    let mut candidate = typed;
    loop {
        if let Some(found) = lookup(candidate) {
            return Some(found);
        }
        // `path:12` and `path:12-40` point into a file.
        if let Some((path, lines)) = candidate.rsplit_once(':')
            && !lines.is_empty()
            && lines.chars().all(|c| c.is_ascii_digit() || c == '-')
            && let Some(found) = lookup(path)
        {
            return Some(found);
        }
        candidate = candidate.strip_suffix(TRAILING)?;
    }
}

/// The skill a `$` token names: the longest known name it starts with,
/// when only punctuation follows.
fn skill_named<'a>(skills: &'a [Skill], token: &str) -> Option<&'a Skill> {
    let mut candidate = token;
    loop {
        if let Some(skill) = skills::find(skills, candidate) {
            return Some(skill);
        }
        candidate = candidate.strip_suffix(TRAILING)?;
    }
}

/// The files, folders and skills named in `text`, in the order they appear,
/// each once. `already` are the attachments the message has anyway.
pub(crate) fn resolve(
    text: &str,
    root: Option<&Path>,
    skills: &[Skill],
    already: &[AiAttachment],
) -> Vec<AiAttachment> {
    let space = Workspace::open(root.map(Path::to_path_buf)).ok();
    let mut found: Vec<AiAttachment> = Vec::new();
    let mut paths = 0;
    let mut before = None;
    let mut rest = text;
    while let Some(sign) = rest.chars().next() {
        let after = &rest[sign.len_utf8()..];
        let starts = (sign == '@' || sign == '$') && can_start(before);
        before = Some(sign);
        rest = after;
        if !starts {
            continue;
        }
        // `@"a path with spaces"`; otherwise the mention ends at white space.
        let quoted = (sign == '@')
            .then(|| after.strip_prefix('"'))
            .flatten()
            .and_then(|inner| inner.split_once('"'));
        let (token, taken) = match quoted {
            Some((inner, _)) => (inner, inner.len() + 2),
            None => {
                let end = after.find(char::is_whitespace).unwrap_or(after.len());
                (&after[..end], end)
            }
        };
        if token.is_empty() {
            continue;
        }
        let attachment = if sign == '$' {
            skill_named(skills, token).map(|skill| AiAttachment::Skill {
                name: skill.info.name.clone(),
            })
        } else {
            space
                .as_ref()
                .filter(|_| paths < MAX_MENTIONS)
                .and_then(|space| existing(space, token))
                .map(|(path, is_dir)| {
                    let path = path.to_string_lossy().into_owned();
                    if is_dir {
                        AiAttachment::Folder { path }
                    } else {
                        AiAttachment::File { path }
                    }
                })
        };
        let Some(attachment) = attachment else {
            continue;
        };
        if sign == '@' {
            paths += 1;
        }
        if !already.contains(&attachment) && !found.contains(&attachment) {
            found.push(attachment);
        }
        before = token.chars().next_back();
        rest = &after[taken..];
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::{SkillDirs, tests::write_skill};

    fn file(root: &Path, relative: &str) -> AiAttachment {
        AiAttachment::File {
            path: root.join(relative).to_string_lossy().into_owned(),
        }
    }

    fn folder(root: &Path, relative: &str) -> AiAttachment {
        AiAttachment::Folder {
            path: root.join(relative).to_string_lossy().into_owned(),
        }
    }

    fn skill(name: &str) -> AiAttachment {
        AiAttachment::Skill { name: name.into() }
    }

    #[test]
    fn mentions_become_attachments() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("src/tools")).unwrap();
        std::fs::create_dir_all(root.join("my docs")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(root.join("src/tools/mod.rs"), "").unwrap();
        std::fs::write(root.join("my docs/plan v2.md"), "").unwrap();
        std::fs::write(root.join("README.md"), "").unwrap();
        write_skill(
            &root.join(".quark/skills"),
            "release-notes",
            "---\nname: release-notes\ndescription: Notes.\n---\n",
        );
        write_skill(
            &root.join(".quark/skills"),
            "pdf",
            "---\nname: pdf\ndescription: PDFs.\n---\n",
        );
        let skills = skills::discover(Some(&root), &SkillDirs::default());
        let found = |text: &str| resolve(text, Some(&root), &skills, &[]);

        assert_eq!(
            found("Explain @src/main.rs and everything in @src/tools/ please"),
            [file(&root, "src/main.rs"), folder(&root, "src/tools")]
        );
        // Punctuation of the sentence, line references and quotes.
        assert_eq!(
            found("See @README.md, (@src/main.rs:12-40) and @\"my docs/plan v2.md\"."),
            [
                file(&root, "README.md"),
                file(&root, "src/main.rs"),
                file(&root, "my docs/plan v2.md"),
            ]
        );
        assert_eq!(found("@src"), [folder(&root, "src")]);
        // Each thing once, and not what is attached anyway.
        assert_eq!(found("@README.md @README.md"), [file(&root, "README.md")]);
        assert!(
            resolve(
                "@README.md",
                Some(&root),
                &skills,
                &[file(&root, "README.md")]
            )
            .is_empty()
        );
        // Not mentions: addresses, things that do not exist, a lone sign,
        // paths that leave the workspace.
        for text in [
            "mail me@README.md",
            "@missing.rs",
            "@ README.md",
            "@../outside",
            "@/etc/hostname",
            "an @ sign",
        ] {
            assert!(found(text).is_empty(), "{text}");
        }

        // Skills.
        assert_eq!(
            found("$release-notes for v0.2, then use $pdf."),
            [skill("release-notes"), skill("pdf")]
        );
        assert_eq!(found("Use ($PDF)"), [skill("pdf")]);
        for text in ["echo $HOME", "it costs$pdf", "$5", "$pdfs", "$"] {
            assert!(found(text).is_empty(), "{text}");
        }
        // Both kinds in one message keep their order.
        assert_eq!(
            found("$pdf @README.md"),
            [skill("pdf"), file(&root, "README.md")]
        );
        // Without a folder open only skills can be named.
        assert_eq!(
            resolve("@README.md $pdf", None, &skills, &[]),
            [skill("pdf")]
        );
    }

    #[test]
    fn a_message_brings_a_bounded_number_of_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut text = String::new();
        for index in 0..MAX_MENTIONS + 5 {
            std::fs::write(root.join(format!("f{index}.txt")), "").unwrap();
            text.push_str(&format!("@f{index}.txt "));
        }
        assert_eq!(resolve(&text, Some(&root), &[], &[]).len(), MAX_MENTIONS);
    }
}
