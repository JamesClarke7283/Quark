// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Skills: folders that teach the assistant how to do one kind of task.
//!
//! A skill is a directory with a `SKILL.md` in it. The file starts with YAML
//! front matter that names the skill and says when to use it; the rest is the
//! instructions, and the directory may hold scripts and reference files the
//! instructions point to. This is the Agent Skills layout that Claude Code and
//! Codex use, so skills written for them work here unchanged.
//!
//! Only names and descriptions go into the system prompt. The instructions are
//! read when they are needed: when the user calls the skill with `$name`, or
//! when the model asks for it through the `skill` tool.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use quark_protocol::{
    Error, Result,
    ai::{AiSkill, SkillScope},
};

use crate::error::clip;

/// The file that makes a directory a skill.
const MANIFEST: &str = "SKILL.md";
/// The most of a `SKILL.md`, or of a file that comes with a skill, that is
/// read.
const MAX_FILE_CHARS: usize = 60_000;
/// Skills beyond this many are not listed.
const MAX_SKILLS: usize = 200;
/// How much of a description goes into the system prompt.
const MAX_DESCRIPTION: usize = 400;
/// The files of a skill that are named when it is loaded.
const MAX_LISTED_FILES: usize = 60;

/// The directories of the user's own skills.
#[derive(Debug, Clone, Default)]
pub(crate) struct SkillDirs {
    /// Quark's configuration directory; its `skills` folder is searched.
    pub user: PathBuf,
    /// The home directory, for the skills other assistants keep there.
    pub home: Option<PathBuf>,
}

/// A skill that was found on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Skill {
    pub info: AiSkill,
    /// The skill's directory.
    pub dir: PathBuf,
    /// The front matter asks that only the user starts this skill, so the
    /// model is not told about it.
    pub user_only: bool,
}

/// `path` as the user would write it: below the home directory it starts
/// with `~`.
fn tilde(path: &Path, home: Option<&Path>) -> String {
    let shown = match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(inside) => Path::new("~").join(inside),
        None => path.to_path_buf(),
    };
    shown.to_string_lossy().replace('\\', "/")
}

/// Where skills are looked for, nearest first: a skill found earlier hides
/// one of the same name found later.
fn roots(workspace: Option<&Path>, dirs: &SkillDirs) -> Vec<(PathBuf, SkillScope, String)> {
    /// The folders other assistants keep skills in, below a project or the
    /// home directory.
    const SHARED: [&str; 3] = [".agents", ".claude", ".codex"];
    let mut roots = Vec::new();
    if let Some(root) = workspace {
        for parent in std::iter::once(".quark").chain(SHARED) {
            roots.push((
                root.join(parent).join("skills"),
                SkillScope::Workspace,
                format!("{parent}/skills"),
            ));
        }
    }
    let home = dirs.home.as_deref();
    let own = dirs.user.join("skills");
    let label = tilde(&own, home);
    roots.push((own, SkillScope::User, label));
    if let Some(home) = home {
        for parent in SHARED {
            roots.push((
                home.join(parent).join("skills"),
                SkillScope::User,
                format!("~/{parent}/skills"),
            ));
        }
    }
    roots
}

/// Whether `name` can follow a `$`: it starts with a letter or digit and goes
/// on with letters, digits and `-`, `_`, `.` or `:`.
pub(crate) fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.len() <= 64
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
        && !name.ends_with(['.', ':'])
}

/// A file split into its YAML front matter and what follows it.
fn split_front_matter(text: &str) -> (Option<&str>, &str) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    else {
        return (None, text);
    };
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim_end();
        if trimmed == "---" || trimmed == "..." {
            return (Some(&rest[..offset]), &rest[offset + line.len()..]);
        }
        offset += line.len();
    }
    // No closing line: the whole file is instructions.
    (None, text)
}

/// What the front matter says, read leniently: a manifest that YAML cannot
/// parse is searched for plain `key: value` lines instead.
#[derive(Debug, Default, PartialEq, Eq)]
struct Front {
    name: Option<String>,
    description: Option<String>,
    user_only: bool,
}

fn parse_front(front: &str) -> Front {
    let text = |value: &yaml_serde::Value| match value {
        yaml_serde::Value::String(text) => Some(text.trim().to_owned()),
        yaml_serde::Value::Number(number) => Some(number.to_string()),
        _ => None,
    };
    match yaml_serde::from_str::<yaml_serde::Value>(front) {
        Ok(yaml_serde::Value::Mapping(map)) => Front {
            name: map.get("name").and_then(text),
            description: map.get("description").and_then(text),
            user_only: map
                .get("disable-model-invocation")
                .and_then(yaml_serde::Value::as_bool)
                .unwrap_or(false),
        },
        _ => {
            let field = |key: &str| {
                front.lines().find_map(|line| {
                    let value = line.strip_prefix(key)?.strip_prefix(':')?.trim();
                    let value = value.trim_matches(['"', '\'']);
                    (!value.is_empty()).then(|| value.to_owned())
                })
            };
            Front {
                name: field("name"),
                description: field("description"),
                user_only: field("disable-model-invocation").as_deref() == Some("true"),
            }
        }
    }
}

/// The first paragraph of the instructions, for a skill without a
/// description.
fn first_paragraph(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .skip_while(|line| line.is_empty() || line.starts_with('#'))
        .take_while(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn read_clipped(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    if bytes.iter().take(8192).any(|byte| *byte == 0) {
        return Err("it is a binary file".to_owned());
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut clipped: String = text.chars().take(MAX_FILE_CHARS).collect();
    if clipped.len() < text.len() {
        clipped.push_str("\n… (the rest of the file was left out)");
    }
    Ok(clipped)
}

/// The skill in `dir`, if there is one.
fn read_skill(dir: &Path, scope: SkillScope, origin: &str) -> Option<Skill> {
    let manifest = dir.join(MANIFEST);
    if !manifest.is_file() {
        return None;
    }
    let text = read_clipped(&manifest).ok()?;
    let (front, body) = split_front_matter(&text);
    let front = front.map(parse_front).unwrap_or_default();
    let folder = dir.file_name()?.to_string_lossy().into_owned();
    // The name is what the user types after `$`; a manifest that names the
    // skill in a way that cannot be typed is known by its folder instead.
    let name = [front.name.as_deref(), Some(folder.as_str())]
        .into_iter()
        .flatten()
        .find(|name| valid_name(name))?
        .to_owned();
    let description = front
        .description
        .filter(|description| !description.is_empty())
        .unwrap_or_else(|| first_paragraph(body));
    Some(Skill {
        info: AiSkill {
            name,
            description: description.split_whitespace().collect::<Vec<_>>().join(" "),
            path: manifest.to_string_lossy().into_owned(),
            scope,
            origin: origin.to_owned(),
        },
        dir: dir.to_path_buf(),
        user_only: front.user_only,
    })
}

/// Every skill there is for the folder that is open, sorted by name. Reads
/// the skill directories; nothing is cached, so a skill that was just written
/// is found at once.
pub(crate) fn discover(workspace: Option<&Path>, dirs: &SkillDirs) -> Vec<Skill> {
    let mut seen = HashSet::new();
    let mut skills = Vec::new();
    for (root, scope, origin) in roots(workspace, dirs) {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        let mut folders: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        folders.sort();
        for folder in folders {
            if skills.len() == MAX_SKILLS {
                break;
            }
            if let Some(skill) = read_skill(&folder, scope, &origin)
                && seen.insert(skill.info.name.to_ascii_lowercase())
            {
                skills.push(skill);
            }
        }
    }
    skills.sort_by(|a, b| a.info.name.cmp(&b.info.name));
    skills
}

/// Start a new skill: a folder called `name` with a `SKILL.md` to fill in,
/// in the open folder's `.quark/skills` or among the user's own skills.
/// Returns the path of the new `SKILL.md`.
pub(crate) fn create(
    name: &str,
    scope: SkillScope,
    workspace: Option<&Path>,
    dirs: &SkillDirs,
) -> Result<PathBuf> {
    let name = name.trim().trim_start_matches('$');
    // What Quark creates keeps to the names every assistant accepts.
    let plain = name.len() <= 64
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !plain {
        return Err(Error::invalid(
            "Name the skill with lower-case letters, digits and hyphens, like release-notes.",
        ));
    }
    let root = match scope {
        SkillScope::Workspace => workspace
            .map(|root| root.join(".quark").join("skills"))
            .ok_or_else(|| {
                Error::invalid("Open a folder first: this skill would be kept in the folder.")
            })?,
        SkillScope::User => dirs.user.join("skills"),
    };
    if find(&discover(workspace, dirs), name).is_some() {
        return Err(Error::invalid(format!(
            "There is a skill called `{name}` already."
        )));
    }
    let dir = root.join(name);
    let manifest = dir.join(MANIFEST);
    if manifest.exists() {
        return Err(Error::invalid(format!(
            "{} exists already.",
            manifest.display()
        )));
    }
    let template = format!(
        "---\nname: {name}\ndescription: What this skill does, and when the assistant should use it.\n---\n\n\
         # {name}\n\n\
         Write the instructions here: the steps to follow, what to check, what the result should\n\
         look like. Keep the description above specific, because it is all the assistant sees\n\
         until it decides to load the skill.\n\n\
         Scripts and longer reference files can sit next to this file; mention them here by their\n\
         path relative to this folder.\n"
    );
    std::fs::create_dir_all(&dir)
        .and_then(|()| std::fs::write(&manifest, template))
        .map_err(|error| {
            Error::other(format!("Could not create {}: {error}", manifest.display()))
        })?;
    Ok(manifest)
}

/// The skill called `name`; upper and lower case are the same.
pub(crate) fn find<'a>(skills: &'a [Skill], name: &str) -> Option<&'a Skill> {
    skills
        .iter()
        .find(|skill| skill.info.name.eq_ignore_ascii_case(name))
}

/// The files that come with a skill, relative to its directory, in order.
fn companions(dir: &Path) -> (Vec<String>, bool) {
    let mut files = Vec::new();
    let mut more = false;
    let walk = ignore::WalkBuilder::new(dir)
        .standard_filters(false)
        .hidden(true)
        .max_depth(Some(4))
        .sort_by_file_name(|a, b| a.cmp(b))
        .build();
    for entry in walk.flatten() {
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let Ok(inside) = entry.path().strip_prefix(dir) else {
            continue;
        };
        let inside = inside.to_string_lossy().replace('\\', "/");
        if inside == MANIFEST {
            continue;
        }
        if files.len() == MAX_LISTED_FILES {
            more = true;
            break;
        }
        files.push(inside);
    }
    (files, more)
}

impl Skill {
    /// The skill's instructions as the model is given them: the body of its
    /// `SKILL.md`, where the skill lives, and which files come with it.
    pub(crate) fn instructions(&self) -> Result<String, String> {
        let text = read_clipped(&self.dir.join(MANIFEST)).map_err(|problem| {
            format!(
                "The skill `{}` could not be read: {problem}.",
                self.info.name
            )
        })?;
        let (_, body) = split_front_matter(&text);
        let mut out = format!("# Skill: {}\n\n{}\n", self.info.name, body.trim());
        let (files, more) = companions(&self.dir);
        out.push_str(&format!(
            "\nThis skill is the folder {}.",
            self.dir.display()
        ));
        if !files.is_empty() {
            out.push_str(&format!(" It also holds: {}", files.join(", ")));
            out.push_str(if more { " and more." } else { "." });
            out.push_str(&format!(
                " Paths in the instructions are relative to that folder: read one of these \
                 files with the `skill` tool (name `{}` and `file`), and run a script by its \
                 full path.",
                self.info.name
            ));
        }
        out.push('\n');
        Ok(out)
    }

    /// One of the files that come with the skill. `file` is relative to the
    /// skill's directory and may not lead out of it.
    pub(crate) fn file(&self, file: &str) -> Result<String, String> {
        let typed = file.trim().trim_start_matches("./");
        if typed.is_empty() {
            return Err("The file name is empty.".to_owned());
        }
        let outside = || {
            format!(
                "{typed} is not inside the skill `{}`. Only the files that come with a skill \
                 can be read this way.",
                self.info.name
            )
        };
        if Path::new(typed).is_absolute() {
            return Err(outside());
        }
        // Symbolic links are followed first: a link in the skill that points
        // elsewhere is as much outside it as `..` is.
        let root = self.dir.canonicalize().map_err(|error| error.to_string())?;
        let real = root.join(typed).canonicalize().map_err(|_| {
            let (files, _) = companions(&self.dir);
            if files.is_empty() {
                format!("The skill `{}` has no file {typed}.", self.info.name)
            } else {
                format!(
                    "The skill `{}` has no file {typed}. It holds: {}.",
                    self.info.name,
                    files.join(", ")
                )
            }
        })?;
        if !real.starts_with(&root) {
            return Err(outside());
        }
        if real.is_dir() {
            return Err(format!("{typed} is a folder, not a file."));
        }
        read_clipped(&real).map_err(|problem| format!("{typed} could not be read: {problem}."))
    }
}

/// The part of the system prompt that tells the model which skills there
/// are. Empty when there are none it may start on its own.
pub(crate) fn prompt_section(skills: &[Skill]) -> String {
    /// Skills listed in the prompt; the rest can still be called by name.
    const LISTED: usize = 60;
    let offered: Vec<&Skill> = skills.iter().filter(|skill| !skill.user_only).collect();
    if offered.is_empty() {
        return String::new();
    }
    let mut section = String::from(
        "\n# Skills\n\nSkills are instructions for particular kinds of task. Before you start a \
         task that one of them covers, load it with the `skill` tool and follow what it says. \
         When the user writes `$name`, the skill's instructions come with their message: follow \
         them without loading the skill again.\n\n",
    );
    for skill in offered.iter().take(LISTED) {
        section.push_str(&format!(
            "- {}: {}\n",
            skill.info.name,
            clip(&skill.info.description, MAX_DESCRIPTION)
        ));
    }
    if offered.len() > LISTED {
        section.push_str(&format!(
            "- … and {} more that the user can call by name.\n",
            offered.len() - LISTED
        ));
    }
    section
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Write a skill into `root/<folder>` and return its directory.
    pub(crate) fn write_skill(root: &Path, folder: &str, manifest: &str) -> PathBuf {
        let dir = root.join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(MANIFEST), manifest).unwrap();
        dir
    }

    fn dirs(user: &Path, home: &Path) -> SkillDirs {
        SkillDirs {
            user: user.to_path_buf(),
            home: Some(home.to_path_buf()),
        }
    }

    #[test]
    fn front_matter_is_read_as_yaml() {
        let (front, body) = split_front_matter(
            "---\nname: release-notes\ndescription: >-\n  Write release notes\n  from the Git log.\nlicense: MIT\n---\n\n# Release notes\n\nDo this.\n",
        );
        assert_eq!(body.trim(), "# Release notes\n\nDo this.");
        assert_eq!(
            parse_front(front.unwrap()),
            Front {
                name: Some("release-notes".into()),
                description: Some("Write release notes from the Git log.".into()),
                user_only: false,
            }
        );
        // Windows line endings, a byte order mark and a quoted value.
        let (front, body) = split_front_matter(
            "\u{feff}---\r\nname: \"pdf\"\r\ndisable-model-invocation: true\r\n---\r\nBody\r\n",
        );
        assert_eq!(body, "Body\r\n");
        let front = parse_front(front.unwrap());
        assert_eq!(front.name.as_deref(), Some("pdf"));
        assert!(front.user_only);
        // Front matter that is not YAML still gives up its plain lines.
        let broken = parse_front("name: fix: things\ndescription: Does [this\n");
        assert_eq!(broken.description.as_deref(), Some("Does [this"));
        // No front matter at all, and front matter that never ends.
        assert_eq!(split_front_matter("# Title\n"), (None, "# Title\n"));
        assert_eq!(
            split_front_matter("---\nname: x\n"),
            (None, "---\nname: x\n")
        );
    }

    #[test]
    fn names_that_can_follow_a_dollar_sign() {
        for name in ["pdf", "release-notes", "a_b", "team:deploy", "v1.2", "7zip"] {
            assert!(valid_name(name), "{name}");
        }
        for name in [
            "",
            "-pdf",
            "my skill",
            "pdf.",
            "team:",
            "naïve",
            &"x".repeat(65),
        ] {
            assert!(!valid_name(name), "{name}");
        }
    }

    #[test]
    fn skills_are_found_nearest_first() {
        let space = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let root = space.path();
        write_skill(
            &root.join(".quark/skills"),
            "deploy",
            "---\nname: deploy\ndescription: Ship this project.\n---\nRun the script.\n",
        );
        // The same name further away is hidden; other names are added.
        write_skill(
            &home.path().join(".claude/skills"),
            "deploy",
            "---\nname: deploy\ndescription: Somebody else's.\n---\n",
        );
        write_skill(
            &home.path().join(".claude/skills"),
            "pdf-forms",
            "---\nname: pdf-forms\ndescription: Fill in PDF forms.\n---\n",
        );
        // A name that cannot be typed falls back to the folder; a missing
        // description to the first paragraph.
        write_skill(
            &user.path().join("skills"),
            "tidy",
            "---\nname: Tidy Up!\n---\n# Tidy\n\nRemove what is\nnot used.\n\nMore.\n",
        );
        write_skill(
            &root.join(".agents/skills"),
            "quiet",
            "---\nname: quiet\ndescription: Only when asked.\ndisable-model-invocation: true\n---\n",
        );
        // Not skills: a folder without a manifest, a file.
        std::fs::create_dir_all(root.join(".quark/skills/empty")).unwrap();
        std::fs::write(root.join(".quark/skills/README.md"), "notes").unwrap();

        let skills = discover(Some(root), &dirs(user.path(), home.path()));
        let names: Vec<&str> = skills
            .iter()
            .map(|skill| skill.info.name.as_str())
            .collect();
        assert_eq!(names, ["deploy", "pdf-forms", "quiet", "tidy"]);
        let deploy = find(&skills, "DEPLOY").unwrap();
        assert_eq!(deploy.info.description, "Ship this project.");
        assert_eq!(deploy.info.scope, SkillScope::Workspace);
        assert_eq!(deploy.info.origin, ".quark/skills");
        assert!(deploy.info.path.ends_with("SKILL.md"));
        let tidy = find(&skills, "tidy").unwrap();
        assert_eq!(tidy.info.description, "Remove what is not used.");
        assert_eq!(tidy.info.scope, SkillScope::User);
        assert_eq!(
            find(&skills, "pdf-forms").unwrap().info.origin,
            "~/.claude/skills"
        );

        // Without a folder open only the user's own skills are there.
        let user_only = discover(None, &dirs(user.path(), home.path()));
        assert_eq!(user_only.len(), 3);
        assert_eq!(
            find(&user_only, "deploy").unwrap().info.description,
            "Somebody else's."
        );

        // The model hears of skills it may start itself, and no others.
        let section = prompt_section(&skills);
        assert!(
            section.contains("- deploy: Ship this project.\n"),
            "{section}"
        );
        assert!(section.contains("`skill` tool"));
        assert!(!section.contains("quiet"));
        assert_eq!(prompt_section(&[]), "");
    }

    #[test]
    fn new_skills_start_from_a_template() {
        let space = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        let dirs = SkillDirs {
            user: user.path().to_path_buf(),
            home: None,
        };
        let made = create(
            "release-notes",
            SkillScope::Workspace,
            Some(space.path()),
            &dirs,
        )
        .unwrap();
        assert_eq!(
            made,
            space.path().join(".quark/skills/release-notes/SKILL.md")
        );
        let own = create("$tidy", SkillScope::User, None, &dirs).unwrap();
        assert_eq!(own, user.path().join("skills/tidy/SKILL.md"));
        // What was made is a skill that can be called at once.
        let found = discover(Some(space.path()), &dirs);
        let names: Vec<&str> = found.iter().map(|skill| skill.info.name.as_str()).collect();
        assert_eq!(names, ["release-notes", "tidy"]);
        assert!(
            found[0]
                .info
                .description
                .starts_with("What this skill does")
        );
        assert!(
            found[0]
                .instructions()
                .unwrap()
                .contains("Write the instructions here")
        );

        let refused = |name: &str, scope, root: Option<&Path>| {
            create(name, scope, root, &dirs).unwrap_err().message
        };
        assert!(refused("tidy", SkillScope::Workspace, Some(space.path())).contains("already"));
        assert!(refused("My Skill", SkillScope::User, None).contains("lower-case"));
        assert!(refused("", SkillScope::User, None).contains("lower-case"));
        assert!(refused("../escape", SkillScope::User, None).contains("lower-case"));
        assert!(refused("local", SkillScope::Workspace, None).contains("Open a folder"));
    }

    #[test]
    fn a_skill_gives_its_instructions_and_its_files() {
        let space = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        let dir = write_skill(
            &space.path().join(".quark").join("skills"),
            "deploy",
            "---\nname: deploy\ndescription: Ship it.\n---\n\nRun `scripts/ship.sh`, then read reference.md.\n",
        );
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(dir.join("scripts/ship.sh"), "#!/bin/sh\necho shipped\n").unwrap();
        std::fs::write(dir.join("reference.md"), "Check the changelog.").unwrap();
        std::fs::write(dir.join("blob.bin"), [0u8, 1, 2]).unwrap();
        let skills = discover(Some(space.path()), &SkillDirs::default());
        let skill = find(&skills, "deploy").unwrap();

        let text = skill.instructions().unwrap();
        assert!(
            text.starts_with("# Skill: deploy\n\nRun `scripts/ship.sh`"),
            "{text}"
        );
        assert!(!text.contains("description:"), "the front matter stays out");
        assert!(text.contains(&format!("the folder {}", dir.display())));
        assert!(
            text.contains("blob.bin, reference.md, scripts/ship.sh."),
            "{text}"
        );

        assert_eq!(skill.file("reference.md").unwrap(), "Check the changelog.");
        assert!(
            skill
                .file("./scripts/ship.sh")
                .unwrap()
                .contains("echo shipped")
        );
        assert!(skill.file("blob.bin").unwrap_err().contains("binary"));
        assert!(skill.file("scripts").unwrap_err().contains("folder"));
        let missing = skill.file("nope.md").unwrap_err();
        assert!(missing.contains("has no file nope.md") && missing.contains("reference.md"));
        // Nothing outside the skill can be read through it.
        let secret = outside.path().join("secret.txt");
        assert!(
            skill
                .file(&secret.to_string_lossy())
                .unwrap_err()
                .contains("not inside")
        );
        let climbing = format!(
            "../../../../{}",
            secret.to_string_lossy().trim_start_matches('/')
        );
        let refused = skill.file(&climbing).unwrap_err();
        assert!(!refused.contains("secret\n") && !refused.is_empty());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&secret, dir.join("link.txt")).unwrap();
            assert!(skill.file("link.txt").unwrap_err().contains("not inside"));
        }
    }
}
