// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Cargo dependency hovers. Parse the editor's snapshot, never run Cargo.
//! Only an ordinary crates.io dependency can cause a sparse index request.

use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use quark_protocol::{
    Pos, Range, TextEdit,
    lang::{CrateUpdate, Hover},
    text::LineIndex,
};
use semver::{Version, VersionReq};
use serde::Deserialize;
use toml_edit::{Document, Item};

use super::{Inner, Snapshot};

const MANIFEST_LIMIT: usize = 1024 * 1024;
const INDEX_LIMIT: usize = 8 * 1024 * 1024;

pub(super) fn manifest(path: &str) -> bool {
    Path::new(path)
        .file_name()
        .is_some_and(|name| name == "Cargo.toml")
}

fn read(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > limit as u64 {
        return None;
    }
    let mut data = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(limit as u64 + 1)
        .read_to_end(&mut data)
        .ok()?;
    (data.len() <= limit).then_some(data)
}

#[derive(Default)]
struct Dependency {
    name: String,
    version: String,
    version_range: Option<Range>,
    features: Vec<String>,
    optional: bool,
    no_defaults: bool,
    source: Option<&'static str>,
}

impl Dependency {
    fn parse(key: &str, item: &Item) -> Option<Self> {
        let attr = |name: &str| item.get(name);
        let name = attr("package").and_then(Item::as_str).unwrap_or(key);
        let version = item
            .as_str()
            .or_else(|| attr("version")?.as_str())
            .unwrap_or("");
        let source = if attr("path").is_some() {
            Some("Local path")
        } else if attr("git").is_some() {
            Some("Git repository")
        } else if attr("registry").is_some() || attr("registry-index").is_some() {
            Some("Alternate registry")
        } else if attr("workspace").and_then(Item::as_bool) == Some(true) {
            Some("Workspace")
        } else if version.is_empty() {
            return None;
        } else {
            None
        };
        let features = attr("features")
            .and_then(Item::as_array)
            .into_iter()
            .flatten()
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect();
        Some(Self {
            name: name.to_owned(),
            version: version.to_owned(),
            version_range: None,
            features,
            optional: attr("optional").and_then(Item::as_bool) == Some(true),
            no_defaults: attr("default-features").and_then(Item::as_bool) == Some(false),
            source,
        })
    }
}

fn at(source: &str, pos: Pos) -> Option<(String, Dependency, Range)> {
    let index = LineIndex::new(source);
    let offset = index.offset_at(source, pos);
    let doc = Document::parse(source).ok()?;
    let root = doc.as_table();
    let workspace = root.get("workspace").and_then(Item::as_table);
    let targets = root
        .get("target")
        .and_then(Item::as_table)
        .into_iter()
        .flat_map(|t| t.iter().filter_map(|(_, item)| item.as_table()));
    for table in std::iter::once(root).chain(workspace).chain(targets) {
        for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
            let Some(deps) = table.get(section).and_then(Item::as_table_like) else {
                continue;
            };
            for (key, item) in deps.iter() {
                let Some(start) = deps.key(key).and_then(|key| key.span()) else {
                    continue;
                };
                // An expanded table's own span covers just its header.
                // Dotted keys can interleave, so match each field separately.
                let mut span = start.start..item.span().map_or(start.end, |s| s.end);
                if let Some(fields) = item.as_table() {
                    for (attr, field) in fields.iter() {
                        let Some(field_key) = fields.key(attr).and_then(|key| key.span()) else {
                            continue;
                        };
                        let Some(value) = field.span() else { continue };
                        let begin = if fields.is_dotted() {
                            index.line_start(index.line_of(field_key.start))
                        } else {
                            field_key.start
                        };
                        if (begin..value.end).contains(&offset) {
                            span = begin..value.end;
                            break;
                        }
                    }
                }
                if span.contains(&offset) {
                    let mut dep = Dependency::parse(key, item)?;
                    let value = item.get("version").unwrap_or(item);
                    if let Some(bytes) = value.span()
                        && bytes.len() == dep.version.len() + 2
                        && dep.version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                    {
                        dep.version_range =
                            Some(index.range_at(source, bytes.start + 1..bytes.end - 1));
                    }
                    return Some((key.to_owned(), dep, index.range_at(source, span)));
                }
            }
        }
    }
    None
}

fn inherited(dir: &Path, key: &str) -> Option<Dependency> {
    let bytes = read(&dir.join("Cargo.toml"), MANIFEST_LIMIT)?;
    let doc = Document::parse(std::str::from_utf8(&bytes).ok()?).ok()?;
    Dependency::parse(key, doc.get("workspace")?.get("dependencies")?.get(key)?)
}

fn locked(bytes: &[u8], name: &str, req: &VersionReq) -> Vec<Version> {
    let mut found = Vec::new();
    if let Ok(input) = std::str::from_utf8(bytes)
        && let Ok(doc) = Document::parse(input)
        && let Some(packages) = doc.get("package").and_then(Item::as_array_of_tables)
    {
        for package in packages {
            let field = |key: &str| package.get(key).and_then(Item::as_str);
            if field("name") == Some(name)
                && field("source") == Some("registry+https://github.com/rust-lang/crates.io-index")
                && let Some(version) = field("version").and_then(|s| Version::parse(s).ok())
                && req.matches(&version)
            {
                found.push(version);
            }
        }
    }
    found
}

// Cargo's sparse index path. Validate before using a name in a URL or on disk.
fn index_path(name: &str) -> Option<String> {
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return None;
    }
    let name = name.to_ascii_lowercase();
    Some(match name.len() {
        1 | 2 => format!("{}/{name}", name.len()),
        3 => format!("3/{}/{name}", &name[..1]),
        4..=64 => format!("{}/{}/{name}", &name[..2], &name[2..4]),
        _ => return None,
    })
}

#[derive(Deserialize)]
struct Release {
    #[serde(rename = "vers", deserialize_with = "version")]
    number: Version,
    #[serde(default)]
    yanked: bool,
    rust_version: Option<String>,
}

fn version<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Version, D::Error> {
    String::deserialize(d)?
        .parse()
        .map_err(serde::de::Error::custom)
}

fn releases(bytes: &[u8]) -> Vec<Release> {
    // Sparse HTTP responses are newline-delimited, Cargo's on-disk cache
    // separates its metadata, version numbers and JSON records with NUL.
    let mut list: Vec<Release> = bytes
        .split(|b| matches!(b, b'\n' | 0))
        .filter(|line| line.starts_with(b"{"))
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect();
    list.sort_unstable_by(|a, b| b.number.cmp(&a.number));
    list
}

fn cached(path: &str) -> Vec<Release> {
    let home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|p| p.join(".cargo")));
    let Some(home) = home else { return Vec::new() };
    let dir = home.join("registry/index/index.crates.io-1949cf8c6b5b557f/.cache");
    read(&dir.join(path), INDEX_LIMIT).map_or_else(Vec::new, |bytes| releases(&bytes))
}

type CachedReleases = (Instant, Arc<Vec<Release>>);

#[derive(Default)]
pub(super) struct Registry {
    entries: tokio::sync::Mutex<HashMap<String, CachedReleases>>,
}

impl Registry {
    async fn fetch(&self, path: &str) -> Arc<Vec<Release>> {
        // Serialize requests and cache misses too, including offline failures.
        // Don't queue stale pointer positions behind a slow network.
        let Ok(mut entries) =
            tokio::time::timeout(Duration::from_millis(300), self.entries.lock()).await
        else {
            return Arc::default();
        };
        if let Some((expires, versions)) = entries.get(path)
            && *expires > Instant::now()
        {
            return versions.clone();
        }
        let url = format!("https://index.crates.io/{path}");
        let list = match crate::reference::download(&url, INDEX_LIMIT, 3).await {
            Some(bytes) => tokio::task::spawn_blocking(move || releases(&bytes))
                .await
                .unwrap_or_default(),
            None => Vec::new(),
        };
        let ttl = if list.is_empty() { 60 } else { 900 };
        let list = Arc::new(list);
        if entries.len() >= 96 {
            entries.clear();
        }
        entries.insert(
            path.to_owned(),
            (Instant::now() + Duration::from_secs(ttl), list.clone()),
        );
        list
    }
}

struct Card {
    version: i32,
    range: Range,
    dep: Dependency,
    alias: String,
    inherited: bool,
    locked: Vec<Version>,
    index: Option<String>,
}

fn prepare(doc: &Snapshot, pos: Pos) -> Option<Card> {
    if doc.text.len_bytes() > MANIFEST_LIMIT {
        return None;
    }
    let (alias, mut dep, range) = at(&doc.text.to_string(), pos)?;
    let dir = Path::new(&doc.path).parent()?;
    let mut dirs = dir
        .ancestors()
        .take_while(|d| *d == dir || doc.root.as_ref().is_some_and(|root| d.starts_with(root)));
    let workspace = dep.source == Some("Workspace");
    if workspace && let Some(mut base) = dirs.clone().skip(1).find_map(|d| inherited(d, &alias)) {
        base.features.extend(dep.features);
        base.features.sort();
        base.features.dedup();
        base.optional |= dep.optional;
        dep = base;
    }
    let index = dep
        .source
        .is_none()
        .then(|| index_path(&dep.name))
        .flatten();
    let locked = if index.is_some()
        && let Ok(req) = VersionReq::parse(&dep.version)
        && let Some(bytes) = dirs.find_map(|d| read(&d.join("Cargo.lock"), INDEX_LIMIT))
    {
        locked(&bytes, &dep.name, &req)
    } else {
        Vec::new()
    };
    Some(Card {
        version: doc.version,
        range,
        dep,
        alias,
        inherited: workspace,
        locked,
        index,
    })
}

// Keep values from untrusted manifests inside one short Markdown code span.
fn code(text: &str) -> String {
    let text: String = text
        .chars()
        .take(120)
        .map(|c| if c.is_control() || c == '`' { ' ' } else { c })
        .collect();
    format!("`{text}`")
}

impl Card {
    fn render(&self, list: &[Release], live: bool) -> Hover {
        let dep = &self.dep;
        let mut title = format!("**{}**", code(&dep.name));
        if self.alias != dep.name {
            title.push_str(&format!(" as {}", code(&self.alias)));
        }
        if self.inherited {
            title.push_str(" · Workspace");
        }
        if dep.optional {
            title.push_str(" · Optional");
        }
        let mut lines = vec![title];
        if let Some(label) = dep.source {
            lines.push(if label == "Workspace" {
                "See the workspace manifest for the version.".into()
            } else {
                label.into()
            });
        }
        if !dep.version.is_empty() {
            lines.push(format!("Required {}", code(&dep.version)));
        }
        if !self.locked.is_empty() {
            let versions = self
                .locked
                .iter()
                .map(|v| {
                    let warning = if list.iter().any(|r| r.number == *v && r.yanked) {
                        " (yanked)"
                    } else {
                        ""
                    };
                    format!("`{v}`{warning}")
                })
                .collect::<Vec<_>>();
            lines.push(format!("Cargo.lock · {}", versions.join(", ")));
        }
        if dep.no_defaults {
            lines.push("Default features disabled".into());
        }
        if !dep.features.is_empty() {
            let names = dep
                .features
                .iter()
                .take(24)
                .map(|f| code(f))
                .collect::<Vec<_>>();
            lines.push(format!("Features · {}", names.join(", ")));
        }
        let mut crate_update = None;
        if self.index.is_some() {
            let req = VersionReq::parse(&dep.version).ok();
            let latest = list.iter().find(|r| !r.yanked && r.number.pre.is_empty());
            let matching = list
                .iter()
                .find(|r| !r.yanked && req.as_ref().is_some_and(|q| q.matches(&r.number)));
            if list.is_empty() {
                lines.push("Version information unavailable".into());
            } else if !live {
                lines.push("*From Cargo’s local cache*".into());
            }
            if let Some(release) = latest {
                if let Some(range) = dep.version_range
                    && let Some(comparator) = req.as_ref().and_then(|r| r.comparators.first())
                    && release.number
                        > Version::new(
                            comparator.major,
                            comparator.minor.unwrap_or(0),
                            comparator.patch.unwrap_or(0),
                        )
                {
                    crate_update = Some(CrateUpdate {
                        version: self.version,
                        edit: TextEdit {
                            range,
                            text: release.number.to_string(),
                        },
                    });
                }
                let note = if req.as_ref().is_some_and(|q| !q.matches(&release.number)) {
                    " · outside requirement"
                } else {
                    ""
                };
                lines.push(format!("Latest stable `{}`{note}", release.number));
            }
            if let Some(release) = matching {
                let rust = release
                    .rust_version
                    .as_deref()
                    .map(|v| format!(" · Rust {}", code(v)))
                    .unwrap_or_default();
                lines.push(format!("Newest match `{}`{rust}", release.number));
            } else if !list.is_empty() {
                lines.push("No matching non-yanked release found".into());
            }
            let name = &dep.name;
            let version = self
                .locked
                .first()
                .filter(|_| self.locked.len() == 1)
                .or_else(|| matching.map(|r| &r.number))
                .map_or_else(|| "latest".to_owned(), Version::to_string);
            lines.push(format!("[Documentation](https://docs.rs/{name}/{version}/) · [Features](https://docs.rs/crate/{name}/{version}/features) · [All versions](https://crates.io/crates/{name}/versions)"));
        }
        Hover {
            crate_update,
            contents: lines.join("  \n"),
            range: Some(self.range),
        }
    }
}

impl Inner {
    pub(super) async fn cargo_hover(&self, doc: &Snapshot, pos: Pos) -> Option<Hover> {
        let snapshot = doc.clone();
        let card = tokio::task::spawn_blocking(move || prepare(&snapshot, pos))
            .await
            .ok()??;
        let Some(path) = card.index.clone() else {
            return Some(card.render(&[], false));
        };
        let online = self.state.lock().settings.crate_version_lookup;
        if online {
            let list = self.registry.fetch(&path).await;
            if !list.is_empty() {
                return Some(card.render(&list, true));
            }
        }
        let list = tokio::task::spawn_blocking(move || cached(&path))
            .await
            .ok()?;
        Some(card.render(&list, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_dependency_entries_and_byte_spans() {
        let text = "# 🦀\n[package]\nname = 'demo'\n[target.'cfg(unix)'.dev-dependencies]\n'alias' = { package = 'real-name', version = '1.2', features = ['std'], optional = true } # test\n";
        let (alias, dep, range) = at(text, Pos::new(4, 48)).unwrap();
        assert_eq!(alias, "alias");
        assert_eq!(dep.name, "real-name");
        assert_eq!(dep.version, "1.2");
        assert_eq!(dep.features, ["std"]);
        assert!(dep.optional);
        assert_eq!(range.start, Pos::new(4, 0));
        assert_eq!(
            range.end.col,
            text.lines().nth(4).unwrap().find(" # test").unwrap() as u32
        );
        for pos in [Pos::new(2, 2), Pos::new(3, 9), Pos::new(4, 92)] {
            assert!(at(text, pos).is_none());
        }
        let (_, dep, _) = at("[build-dependencies.cc]\nversion = '1'\n", Pos::new(1, 11)).unwrap();
        assert_eq!(dep.name, "cc");
        assert_eq!(dep.version, "1");
        assert!(at("[dependencies]\nx = {", Pos::new(1, 0)).is_none());
    }

    #[test]
    fn non_public_sources_have_no_index() {
        for spec in [
            "path = '../local'",
            "git = 'https://example.org'",
            "registry = 'private'",
            "workspace = true",
        ] {
            let text = format!("[dependencies]\nsecret = {{ {spec}, version = '1' }}");
            let (_, dep, _) = at(&text, Pos::new(1, 2)).unwrap();
            assert!(dep.source.is_some());
        }
        assert!(index_path("../bad").is_none());
        assert!(index_path("😅").is_none());
        assert_eq!(index_path("A").unwrap(), "1/a");
        assert_eq!(index_path("log").unwrap(), "3/l/log");
        assert_eq!(index_path("serde").unwrap(), "se/rd/serde");
    }

    #[test]
    fn newest_compatible_is_not_always_latest_stable() {
        let bytes = b"header\0{\"vers\":\"1.8.0\",\"rust_version\":\"1.74\"}\0{\"vers\":\"2.0.0\"}\n{\"vers\":\"1.9.0\",\"yanked\":true}\n{\"vers\":\"3.0.0-beta.1\"}";
        let card = Card {
            version: 1,
            range: Range::point(Pos::new(1, 0)),
            dep: Dependency {
                name: "sample".into(),
                version: "1".into(),
                ..Default::default()
            },
            alias: "sample".into(),
            inherited: false,
            index: index_path("sample"),
            locked: vec![Version::parse("1.9.0").unwrap()],
        };
        let text = card.render(&releases(bytes), true).contents;
        for expected in [
            "Latest stable `2.0.0` · outside requirement",
            "Newest match `1.8.0`",
            "Rust `1.74`",
            "`1.9.0` (yanked)",
            "docs.rs/sample/1.9.0/",
        ] {
            assert!(text.contains(expected), "{text}");
        }
    }

    #[test]
    fn edits_only_the_numeric_literal_of_the_current_document() {
        let text = "[dependencies]\nalias = { version = '1.1', package = 'real', optional = true }";
        let (alias, dep, range) = at(text, Pos::new(1, 3)).unwrap();
        let card = Card {
            version: 7,
            range,
            alias,
            dep,
            inherited: false,
            locked: vec![],
            index: index_path("real"),
        };
        let list = releases(br#"{"vers":"2.0.0"}"#);
        let update = card.render(&list, true).crate_update.unwrap();
        assert_eq!(update.version, 7);
        let mut changed = text.to_owned();
        changed.replace_range(
            LineIndex::new(text).byte_range(text, update.edit.range),
            &update.edit.text,
        );
        assert_eq!(changed, text.replace("'1.1'", "'2.0.0'"));
        for req in ["=1.1", "~1", ">=1, <2", "1.*", "1.0.0-beta.1"] {
            let (_, dep, _) = at(&text.replace("1.1", req), Pos::new(1, 1)).unwrap();
            assert_eq!(dep.version_range, None);
        }
    }

    #[test]
    fn member_uses_workspace_requirement_and_lock() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        std::fs::write(root.join("Cargo.toml"), "[workspace.dependencies]\nshort = { package = 'long', version = '1', features = ['derive'] }").unwrap();
        std::fs::write(root.join("Cargo.lock"), "[[package]]\nname = 'long'\nversion = '1.4.0'\nsource = 'registry+https://github.com/rust-lang/crates.io-index'\n[[package]]\nname = 'long'\nversion = '1.5.0'\n").unwrap();
        let doc = Snapshot {
            path: root
                .join("member/Cargo.toml")
                .to_string_lossy()
                .into_owned(),
            uri: None,
            language: quark_protocol::Language::Toml,
            version: 1,
            text: crate::text::Text::new(
                "[dependencies]\nshort.workspace = true\nshort.features = ['extra']\n",
            ),
            revision: 1,
            root: Some(root.to_owned()),
            options: Default::default(),
        };
        let card = prepare(&doc, Pos::new(1, 1)).unwrap();
        assert_eq!(card.dep.name, "long");
        assert_eq!(card.dep.features, ["derive", "extra"]);
        assert_eq!(card.locked, [Version::parse("1.4.0").unwrap()]);
    }
}
