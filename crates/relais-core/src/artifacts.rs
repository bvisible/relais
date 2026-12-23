//! A local copy of every artifact published from this Mac.
//!
//! An artifact belongs to the account that published it, and Claude writes its
//! page to a temporary folder before publishing it: after a switch, the other
//! account can neither change it nor find its source. A `PostToolUse` hook on
//! Claude Code's `Artifact` tool, and on the tools of its artifacts server,
//! hands each publish to [`Library::record`], which copies the page and its
//! files and notes the link and the account. What could not be copied is noted
//! too ([`Entry::missing`]), so that a switch can warn about it.
//! Relais never publishes, reads or shares an artifact itself, and reads no
//! credential: only the tool's input and result, and the session's account id.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{Error, Result};
use crate::fsutil;
use crate::layout::Layout;
use crate::registry::Registry;

/// Earlier copies kept for each artifact.
pub const VERSIONS_KEPT: usize = 5;
/// A file larger than this is not copied.
pub const LARGEST_FILE: u64 = 64 * 1024 * 1024;
/// The index format. Version 2 keeps every file of an artifact; version 1
/// kept only those of its last publish.
const INDEX_VERSION: u64 = 2;
/// In [`Entry::missing`]: files Relais cannot name.
pub const UNKNOWN_FILES: &str = "*";

/// What the library knows about one artifact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    /// The last part of the link, which names the artifact's folder.
    pub key: String,
    pub url: String,
    /// The id the artifacts server's tools take.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The Relais account that published it, when the session told which.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_uuid: Option<String>,
    /// Whether the publishing account owns it, as the tool reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owned: Option<bool>,
    /// The folder the session worked in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Where the page was published from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The page, relative to the copy's folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<String>,
    /// Every file of the copy, relative to its folder.
    #[serde(default)]
    pub files: Vec<String>,
    /// Published files the copy lacks or holds in an older state;
    /// [`UNKNOWN_FILES`] when Relais cannot tell which.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
    /// The type the artifact was made from (slides, a design, a document).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub type_url: Option<String>,
    /// The artifact this one was published again from, on another account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continues: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub created: i64,
    pub updated: i64,
    pub publishes: u32,
}

/// Who published, as the Claude Code session tells it in its environment.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Publisher {
    pub account_uuid: Option<String>,
    pub email: Option<String>,
    /// `CLAUDE_CONFIG_DIR`; `None` is the default profile.
    pub config_dir: Option<PathBuf>,
}

impl Publisher {
    pub fn from_env() -> Self {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        Publisher {
            account_uuid: var("CLAUDE_CODE_ACCOUNT_UUID"),
            email: var("CLAUDE_CODE_USER_EMAIL"),
            config_dir: var("CLAUDE_CONFIG_DIR").map(PathBuf::from),
        }
    }
}

type Pairs = Vec<(String, String)>;

/// One publish, whichever tool made it.
#[derive(Default)]
struct Publication {
    url: String,
    /// The tool's input and its answer.
    input: Value,
    result: Value,
    cwd: Option<PathBuf>,
    /// Where the page was published from.
    source: Option<PathBuf>,
    /// The page's published path, when this publish sent it.
    page: Option<String>,
    /// Published path and local file, for each file sent.
    copies: Vec<(String, PathBuf)>,
    dropped: Vec<String>,
    /// The files sent become the artifact's only ones.
    replace: bool,
    /// Files published that this Mac does not have.
    lost: Vec<String>,
    /// The version it was made on, for an artifact that existed.
    base_version: Option<String>,
    /// Text sent instead of a file, for the page.
    content: Option<String>,
    /// Replacements made in a file, by default the page.
    edits: Option<(Option<String>, Pairs)>,
    /// Files taken from another artifact: its id, then (its path, path here).
    taken: Option<(String, Pairs)>,
}

pub struct Library {
    dir: PathBuf,
}

impl Library {
    pub fn new(layout: &Layout) -> Self {
        Library {
            dir: layout.relais_dir.join("artifacts"),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Records what one `PostToolUse` event published, from the `Artifact`
    /// tool or the artifacts server's. `Ok(None)` for anything else: another
    /// action, a failed publish.
    pub fn record(
        &self,
        registry: &Registry,
        event: &Value,
        publisher: &Publisher,
        now: i64,
    ) -> Result<Option<Entry>> {
        let name = event.get("tool_name").and_then(Value::as_str);
        if let Some(tool) = name.and_then(server_tool) {
            return self.record_server(registry, event, tool, publisher, now);
        }
        if name != Some("Artifact") {
            return Ok(None);
        }
        let input = event.get("tool_input").cloned().unwrap_or(Value::Null);
        let action = input
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("publish");
        if action != "publish" || input.get("asset").and_then(Value::as_bool) == Some(true) {
            return Ok(None);
        }
        let result = event.get("tool_response").cloned().unwrap_or(Value::Null);
        let Some(url) = result
            .get("url")
            .and_then(Value::as_str)
            .filter(|u| is_artifact_link(u))
        else {
            return Ok(None);
        };
        let cwd = event.get("cwd").and_then(Value::as_str).map(PathBuf::from);
        let base = match (input.get("root").and_then(Value::as_str), &cwd) {
            (Some(root), Some(cwd)) => cwd.join(root),
            (Some(root), None) => PathBuf::from(root),
            (None, Some(cwd)) => cwd.clone(),
            (None, None) => PathBuf::new(),
        };
        let page_source = input
            .get("file_path")
            .and_then(Value::as_str)
            .map(|path| resolve(&base, cwd.as_deref(), path))
            .filter(|path| path.is_file());
        let mut copies: Vec<(String, PathBuf)> = Vec::new();
        if let Some(source) = &page_source {
            let served = source
                .strip_prefix(&base)
                .ok()
                .and_then(|relative| safe_relative(&relative.to_string_lossy()))
                .or_else(|| source.file_name().map(|n| n.to_string_lossy().into_owned()));
            if let Some(served) = served {
                copies.push((served, source.clone()));
            }
        }
        // `null` in the `files` map removes that file from the artifact.
        let dropped: Vec<String> = match input.get("files") {
            Some(Value::Object(map)) => map
                .iter()
                .filter(|(_, source)| source.is_null())
                .filter_map(|(served, _)| safe_relative(served))
                .collect(),
            _ => Vec::new(),
        };
        for (served, from) in supporting_files(&input) {
            let Some(served) = safe_relative(&served) else {
                continue;
            };
            let mut source = resolve(&base, cwd.as_deref(), &from);
            if !source.is_file() {
                // Last resort: next to the page.
                if let Some(dir) = page_source.as_deref().and_then(Path::parent) {
                    source = dir.join(&from);
                }
            }
            if source.is_file() && !copies.iter().any(|(s, _)| *s == served) {
                copies.push((served, source));
            }
        }

        let page = page_source
            .as_ref()
            .and_then(|_| copies.first())
            .map(|(served, _)| served.clone());
        let publication = Publication {
            url: url.to_string(),
            cwd,
            source: page_source,
            page,
            copies,
            dropped,
            input,
            result,
            ..Publication::default()
        };
        self.publish(registry, publication, publisher, now)
    }

    /// Records an event of the artifacts server's tool `tool`.
    fn record_server(
        &self,
        registry: &Registry,
        event: &Value,
        tool: &str,
        publisher: &Publisher,
        now: i64,
    ) -> Result<Option<Entry>> {
        let input = event.get("tool_input").cloned().unwrap_or(Value::Null);
        let answer = answer_of(event.get("tool_response").unwrap_or(&Value::Null));
        let text = |name: &str| input.get(name).and_then(Value::as_str).map(String::from);
        if tool == "delete_artifact" {
            if let Some(slug) = text("slug") {
                self.forget(&slug)?;
            }
            return Ok(None);
        }
        let Some(result) = answer else {
            return Ok(None);
        };
        if let Some(listed) = result.get("artifacts").and_then(Value::as_array) {
            self.compare(registry, listed, publisher)?;
            return Ok(None);
        }
        let Some(url) = result
            .get("url")
            .and_then(Value::as_str)
            .filter(|u| is_artifact_link(u))
        else {
            return Ok(None);
        };
        let mut publication = Publication {
            url: url.to_string(),
            cwd: event.get("cwd").and_then(Value::as_str).map(PathBuf::from),
            base_version: text("base_version"),
            ..Publication::default()
        };
        match tool {
            "publish_files" => {
                let cwd = publication.cwd.clone().unwrap_or_default();
                for file in input
                    .get("files")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let Some(served) = file
                        .get("as")
                        .and_then(Value::as_str)
                        .and_then(safe_relative)
                    else {
                        continue;
                    };
                    let path = file
                        .get("path")
                        .and_then(Value::as_str)
                        .map(|path| cwd.join(path));
                    match path.filter(|path| path.is_file()) {
                        Some(path) => {
                            if served == PAGE {
                                publication.source = Some(path.clone());
                                publication.page = Some(served.clone());
                            }
                            publication.copies.push((served, path));
                        }
                        None => publication.lost.push(served),
                    }
                }
                publication.dropped = input
                    .get("remove")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter_map(safe_relative)
                    .collect();
                publication.replace = text("mode").as_deref() == Some("replace");
            }
            "publish_version" => publication.content = text("content"),
            "edit_version" => {
                let edits = input
                    .get("edits")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|edit| {
                        let part = |name: &str| edit.get(name)?.as_str().map(String::from);
                        Some((part("old_text")?, part("new_text")?))
                    })
                    .collect();
                publication.edits = Some((text("path"), edits));
            }
            "copy_file" => {
                let pair = |value: &Value| {
                    let part = |name: &str| value.get(name)?.as_str().and_then(safe_relative);
                    Some((part("from_path")?, part("as")?))
                };
                let more = input.get("more_files").and_then(Value::as_array);
                let files = std::iter::once(&input)
                    .chain(more.into_iter().flatten())
                    .filter_map(pair)
                    .collect();
                publication.taken = text("from_slug").map(|from| (from, files));
            }
            "create_from_type" => {}
            // A tool this Relais does not know, whose answer is a publish's:
            // the copy is behind, and the user will hear of it.
            _ if result.get("history").is_some() && result.get("version").is_some() => {
                publication.lost.push(UNKNOWN_FILES.into());
            }
            _ => return Ok(None),
        }
        publication.input = input;
        if tool == "create_from_type" {
            if let Some(slug) = publication.input.get("slug").and_then(Value::as_str) {
                let link = format!("https://claude.ai/artifact/{slug}");
                publication.input["type_url"] = json!(link);
            }
        }
        publication.result = result;
        self.publish(registry, publication, publisher, now)
    }

    /// Copies what a publish sent and notes the artifact.
    fn publish(
        &self,
        registry: &Registry,
        publication: Publication,
        publisher: &Publisher,
        now: i64,
    ) -> Result<Option<Entry>> {
        let Publication {
            url,
            input,
            result,
            cwd,
            source: page_source,
            page: mut new_page,
            mut copies,
            mut dropped,
            replace,
            mut lost,
            base_version,
            content,
            edits,
            taken,
        } = publication;
        let Some(key) = key_of(&url) else {
            return Ok(None);
        };
        fs::create_dir_all(&self.dir).map_err(|e| Error::io(&self.dir, e))?;
        let index_path = self.index_path();
        let _lock = fsutil::ConfigLock::acquire(&index_path, Duration::from_secs(10))?;
        // Best effort: a copy left scattered stays as it was.
        let _ = self.repair_locked();
        let mut entries = self.load_index()?;
        // The same event heard twice says nothing new.
        let heard = entries.iter().find(|e| e.key == key);
        if let Some(entry) = heard.filter(|e| base_version.is_some() && e.missing.is_empty()) {
            if entry.version.as_deref() == result.get("version").and_then(Value::as_str) {
                return Ok(Some(entry.clone()));
            }
        }
        let continues = page_source
            .as_deref()
            .and_then(|source| self.followed(&entries, &key, source));
        let version = result
            .get("version")
            .and_then(Value::as_str)
            .map(String::from);
        let text =
            |value: &Value, name: &str| value.get(name).and_then(Value::as_str).map(String::from);
        let previous = entries
            .iter()
            .position(|e| e.key == key)
            .map(|i| entries.remove(i));
        // The copy is the published version only when the publish was made on
        // the version last copied.
        let behind = base_version.is_some()
            && previous.as_ref().and_then(|p| p.version.as_ref()) != base_version.as_ref();
        let staged = Staged::new(&self.dir);
        if let Some(content) = &content {
            copies.push((PAGE.into(), staged.write(PAGE, content)?));
            new_page = Some(PAGE.into());
        }
        if let Some((path, edits)) = &edits {
            let target = path
                .as_deref()
                .and_then(safe_relative)
                .or_else(|| previous.as_ref().and_then(|p| p.page.clone()))
                .unwrap_or_else(|| PAGE.into());
            let known = previous.as_ref().filter(|p| {
                !behind && !p.missing.iter().any(|m| m == UNKNOWN_FILES || *m == target)
            });
            let edited = known
                .and_then(|p| fs::read_to_string(self.current_dir(p).join(&target)).ok())
                .and_then(|text| apply_edits(text, edits));
            match edited {
                Some(text) => copies.push((target.clone(), staged.write(&target, &text)?)),
                None => lost.push(target),
            }
        }
        if let Some((from, files)) = &taken {
            let other = entries.iter().find(|e| e.is_slug(from));
            for (path, served) in files {
                let source = other
                    .filter(|e| e.missing.is_empty())
                    .map(|e| self.current_dir(e).join(path))
                    .filter(|source| source.is_file());
                match source {
                    Some(source) => copies.push((served.clone(), source)),
                    None => lost.push(served.clone()),
                }
            }
        }
        copies.retain(|(served, source)| {
            let fits = fs::metadata(source).is_ok_and(|m| m.len() <= LARGEST_FILE);
            if !fits {
                lost.push(served.clone());
            }
            fits
        });
        if replace {
            for file in previous.iter().flat_map(|p| &p.files) {
                if !copies.iter().any(|(served, _)| served == file) {
                    dropped.push(file.clone());
                }
            }
        }
        let typed = text(&input, "type_url").is_some()
            || previous.as_ref().is_some_and(is_typed)
            || new_page.as_deref().is_some_and(|page| page.contains('/'));
        // A page published under a new name replaces the old page; the data
        // files of an artifact made from a type all stay.
        if !typed {
            if let (Some(old), Some(new)) = (
                previous.as_ref().and_then(|p| p.page.clone()),
                new_page.as_ref(),
            ) {
                if old != *new {
                    dropped.push(old);
                }
            }
        }
        let written = if copies.is_empty() && dropped.is_empty() {
            None
        } else {
            Some(self.store(&key, &copies, &dropped, version.as_deref(), now)?)
        };
        let files = written.unwrap_or_else(|| {
            previous
                .as_ref()
                .map(|p| p.files.clone())
                .unwrap_or_default()
        });
        let mut missing: BTreeSet<String> = previous
            .iter()
            .flat_map(|p| p.missing.iter().cloned())
            .collect();
        if behind {
            missing.insert(UNKNOWN_FILES.into());
        }
        let count = result.get("own_file_count").and_then(Value::as_u64);
        if lost.is_empty() && (replace || count == Some(copies.len() as u64)) {
            missing.clear();
        }
        for file in copies.iter().map(|(served, _)| served).chain(&dropped) {
            missing.remove(file);
        }
        missing.extend(lost);
        let named = missing
            .iter()
            .filter(|m| *m != UNKNOWN_FILES && !files.contains(m))
            .count();
        if count.is_some_and(|count| count != (files.len() + named) as u64) {
            missing.insert(UNKNOWN_FILES.into());
        }
        let page_name = new_page.clone().filter(|page| files.contains(page));
        let title = text(&result, "title")
            .or_else(|| text(&input, "title"))
            .or_else(|| {
                let page = new_page.as_ref()?;
                let (_, source) = copies.iter().find(|(served, _)| served == page)?;
                html_title(source)
            })
            .or_else(|| previous.as_ref().map(|p| p.title.clone()))
            .unwrap_or_else(|| key.clone());
        let account = registry_account(registry, publisher);
        let title_text = title;
        let entry = Entry {
            key: key.clone(),
            url,
            slug: text(&result, "slug")
                .or_else(|| text(&result, "artifact_id"))
                .or_else(|| previous.as_ref().and_then(|p| p.slug.clone())),
            title: title_text.clone(),
            icon: text(&input, "icon").or_else(|| previous.as_ref().and_then(|p| p.icon.clone())),
            description: text(&input, "description")
                .or_else(|| previous.as_ref().and_then(|p| p.description.clone())),
            account: account.as_ref().map(|a| a.alias.clone()),
            email: account
                .as_ref()
                .and_then(|a| a.email.clone())
                .or_else(|| publisher.email.clone()),
            account_uuid: account
                .as_ref()
                .and_then(|a| a.account_uuid.clone())
                .or_else(|| publisher.account_uuid.clone()),
            owned: result
                .get("owned")
                .and_then(Value::as_bool)
                .or_else(|| previous.as_ref().and_then(|p| p.owned)),
            project: cwd
                .as_ref()
                .map(|c| c.display().to_string())
                .or_else(|| previous.as_ref().and_then(|p| p.project.clone())),
            source: page_source
                .as_ref()
                .map(|s| s.display().to_string())
                .or_else(|| previous.as_ref().and_then(|p| p.source.clone())),
            page: page_name.or_else(|| previous.as_ref().and_then(|p| p.page.clone())),
            files,
            missing: missing.into_iter().collect(),
            type_url: text(&input, "type_url")
                .or_else(|| previous.as_ref().and_then(|p| p.type_url.clone())),
            continues: continues
                .or_else(|| previous.as_ref().and_then(|p| p.continues.clone()))
                .or_else(|| {
                    // Made again from its own folder after a switch: the
                    // same title, newly published by another account.
                    let alias = account.as_ref().map(|a| a.alias.as_str())?;
                    previous
                        .is_none()
                        .then(|| same_title_elsewhere(&entries, &key, &title_text, alias))
                        .flatten()
                }),
            version: version.or_else(|| previous.as_ref().and_then(|p| p.version.clone())),
            created: previous.as_ref().map(|p| p.created).unwrap_or(now),
            updated: now,
            publishes: previous.as_ref().map(|p| p.publishes).unwrap_or(0) + 1,
        };
        entries.insert(0, entry.clone());
        self.save_index(&entries)?;
        Ok(Some(entry))
    }

    /// Notes, from the account's own list of artifacts as a session read it,
    /// those this library lacks or holds in an older version.
    fn compare(&self, registry: &Registry, listed: &[Value], publisher: &Publisher) -> Result<()> {
        let text = |item: &Value, name: &str| item.get(name)?.as_str().map(String::from);
        let account = registry_account(registry, publisher);
        fs::create_dir_all(&self.dir).map_err(|e| Error::io(&self.dir, e))?;
        let _lock = fsutil::ConfigLock::acquire(&self.index_path(), Duration::from_secs(10))?;
        let _ = self.repair_locked();
        let mut entries = self.load_index()?;
        let mut changed = false;
        for item in listed {
            if text(item, "rel").as_deref() != Some("mine") {
                continue;
            }
            let (Some(url), Some(version)) = (text(item, "url"), text(item, "version")) else {
                continue;
            };
            let Some(key) = key_of(&url) else {
                continue;
            };
            let at = version_time(&version).unwrap_or(0);
            if let Some(entry) = entries.iter_mut().find(|e| e.key == key) {
                // A list read before the last publish says nothing new.
                let known = entry.version.as_deref().and_then(version_time);
                if entry.version.as_ref() != Some(&version) && known.is_none_or(|k| at > k) {
                    entry.version = Some(version);
                    entry.updated = entry.updated.max(at);
                    if !entry.missing.iter().any(|m| m == UNKNOWN_FILES) {
                        entry.missing.insert(0, UNKNOWN_FILES.into());
                    }
                    changed = true;
                }
                if entry.slug.is_none() {
                    entry.slug = text(item, "slug");
                    changed |= entry.slug.is_some();
                }
                continue;
            }
            entries.push(Entry {
                title: text(item, "title").unwrap_or_else(|| key.clone()),
                key,
                url,
                slug: text(item, "slug"),
                icon: None,
                description: None,
                account: account.map(|a| a.alias.clone()),
                email: account
                    .and_then(|a| a.email.clone())
                    .or_else(|| publisher.email.clone()),
                account_uuid: account
                    .and_then(|a| a.account_uuid.clone())
                    .or_else(|| publisher.account_uuid.clone()),
                owned: Some(true),
                project: None,
                source: None,
                page: None,
                files: Vec::new(),
                missing: vec![UNKNOWN_FILES.into()],
                type_url: text(item, "type_slug")
                    .map(|slug| format!("https://claude.ai/artifact/{slug}")),
                continues: None,
                version: Some(version),
                created: at,
                updated: at,
                publishes: 0,
            });
            changed = true;
        }
        if changed {
            self.save_index(&entries)?;
        }
        Ok(())
    }

    /// A deleted artifact has nothing left to copy; a copy already made stays.
    fn forget(&self, slug: &str) -> Result<()> {
        if !self.index_path().is_file() {
            return Ok(());
        }
        let _lock = fsutil::ConfigLock::acquire(&self.index_path(), Duration::from_secs(10))?;
        let mut entries = self.load_index()?;
        entries.retain(|e| !(e.is_slug(slug) && e.files.is_empty()));
        for entry in entries.iter_mut().filter(|e| e.is_slug(slug)) {
            entry.missing.clear();
        }
        self.save_index(&entries)
    }

    /// The artifacts of `alias` whose copy is missing or behind: once another
    /// account is in place, their latest state is out of reach.
    pub fn without_copy(&self, alias: &str) -> Result<Vec<Entry>> {
        let mut entries = self.list()?;
        entries.retain(|e| {
            !e.missing.is_empty() && e.account.as_deref() == Some(alias) && e.owned != Some(false)
        });
        Ok(entries)
    }

    /// Makes `folder`, an artifact's files as read back from its link, its
    /// whole copy. `Ok(None)` when the library does not know the artifact.
    pub fn keep(&self, query: &str, folder: &Path, now: i64) -> Result<Option<Entry>> {
        let copies: Vec<(String, PathBuf)> = files_under(folder)
            .into_iter()
            .map(|file| (file.clone(), folder.join(file)))
            .collect();
        if copies.is_empty() || !self.index_path().is_file() {
            return Ok(None);
        }
        let _lock = fsutil::ConfigLock::acquire(&self.index_path(), Duration::from_secs(10))?;
        let _ = self.repair_locked();
        let mut entries = self.load_index()?;
        let key = key_of(query).unwrap_or_else(|| query.to_string());
        let Some(entry) = entries.iter_mut().find(|e| e.key == key || e.is_slug(&key)) else {
            return Ok(None);
        };
        let dropped: Vec<String> = entry
            .files
            .iter()
            .filter(|file| !copies.iter().any(|(served, _)| served == *file))
            .cloned()
            .collect();
        entry.files = self.store(&entry.key, &copies, &dropped, entry.version.as_deref(), now)?;
        entry.missing = copies
            .iter()
            .filter(|(_, source)| !fs::metadata(source).is_ok_and(|m| m.len() <= LARGEST_FILE))
            .map(|(served, _)| served.clone())
            .collect();
        if entry.files.iter().any(|file| file == PAGE) {
            entry.page = Some(PAGE.into());
        }
        let entry = entry.clone();
        self.save_index(&entries)?;
        Ok(Some(entry))
    }

    /// Every artifact, the most recently published first.
    pub fn list(&self) -> Result<Vec<Entry>> {
        let mut entries = self.load_index()?;
        entries.sort_by_key(|e| std::cmp::Reverse(e.updated));
        Ok(entries)
    }

    /// The latest artifact whose key, link or title matches `query`.
    pub fn find(&self, query: &str) -> Result<Option<Entry>> {
        let wanted = query.trim();
        if wanted.is_empty() {
            return Ok(None);
        }
        let lower = wanted.to_lowercase();
        Ok(self.list()?.into_iter().find(|e| {
            e.key == wanted
                || e.url == wanted
                || key_of(wanted).as_deref() == Some(e.key.as_str())
                || e.title.to_lowercase().contains(&lower)
        }))
    }

    fn index_path(&self) -> PathBuf {
        self.dir.join("index.json")
    }

    fn load_index(&self) -> Result<Vec<Entry>> {
        let path = self.index_path();
        let Some(value) = fsutil::read_json(&path)? else {
            return Ok(Vec::new());
        };
        let list = value
            .get("artifacts")
            .cloned()
            .unwrap_or(Value::Array(Vec::new()));
        serde_json::from_value(list).map_err(|e| Error::Json { path, source: e })
    }

    fn save_index(&self, entries: &[Entry]) -> Result<()> {
        fsutil::write_json_atomic(
            &self.index_path(),
            &json!({ "version": INDEX_VERSION, "artifacts": entries }),
        )
    }

    fn index_version(&self) -> u64 {
        fsutil::read_json(&self.index_path())
            .ok()
            .flatten()
            .and_then(|value| value.get("version")?.as_u64())
            .unwrap_or(1)
    }

    /// The artifact a page published to `key` came from: the page sits in
    /// another artifact's copy, or has exactly that copy's content.
    fn followed(&self, entries: &[Entry], key: &str, source: &Path) -> Option<String> {
        let source = fs::canonicalize(source).ok()?;
        let library = fs::canonicalize(&self.dir).ok()?;
        if let Ok(inside) = source.strip_prefix(&library) {
            let owner = inside
                .components()
                .next()?
                .as_os_str()
                .to_string_lossy()
                .into_owned();
            return (owner != key && entries.iter().any(|e| e.key == owner)).then_some(owner);
        }
        let content = fs::read(&source).ok()?;
        entries
            .iter()
            .filter(|e| e.key != key)
            .find(|e| {
                e.page
                    .as_ref()
                    .map(|page| self.current_dir(e).join(page))
                    .and_then(|page| fs::read(page).ok())
                    .is_some_and(|theirs| theirs == content)
            })
            .map(|e| e.key.clone())
    }

    /// Makes the artifact's new `current` folder: what it held, with the files
    /// of `copies` added or replaced and those of `dropped` removed, as the
    /// published artifact keeps the files a publish leaves out. The previous
    /// folder moves to `versions`. Returns every file of the copy.
    fn store(
        &self,
        key: &str,
        copies: &[(String, PathBuf)],
        dropped: &[String],
        version: Option<&str>,
        now: i64,
    ) -> Result<Vec<String>> {
        let home = self.dir.join(key);
        let incoming = home.join(format!(".incoming-{}", std::process::id()));
        if incoming.exists() {
            fs::remove_dir_all(&incoming).map_err(|e| Error::io(&incoming, e))?;
        }
        fs::create_dir_all(&incoming).map_err(|e| Error::io(&incoming, e))?;
        let current = home.join("current");
        if current.is_dir() {
            for file in files_under(&current) {
                link_or_copy(&current.join(&file), &incoming.join(&file))?;
            }
        }
        for file in dropped {
            let target = incoming.join(file);
            if target.is_file() {
                fs::remove_file(&target).map_err(|e| Error::io(&target, e))?;
            }
        }
        for (served, source) in copies {
            let too_large = fs::metadata(source)
                .map(|m| m.len() > LARGEST_FILE)
                .unwrap_or(true);
            if too_large {
                continue;
            }
            let target = incoming.join(served);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
            }
            // The file may be a link to an earlier copy's: never write through it.
            if target.exists() {
                fs::remove_file(&target).map_err(|e| Error::io(&target, e))?;
            }
            fs::copy(source, &target).map_err(|e| Error::io(&target, e))?;
        }
        if current.exists() {
            let versions = home.join("versions");
            fs::create_dir_all(&versions).map_err(|e| Error::io(&versions, e))?;
            let label = version
                .and_then(safe_relative)
                .filter(|v| !v.contains('/'))
                .unwrap_or_default();
            let mut aside = versions.join(format!("{now:012}-{label}"));
            let mut n = 1;
            while aside.exists() {
                aside = versions.join(format!("{now:012}-{label}-{n}"));
                n += 1;
            }
            fs::rename(&current, &aside).map_err(|e| Error::io(&aside, e))?;
            let mut kept: Vec<PathBuf> = fs::read_dir(&versions)
                .map_err(|e| Error::io(&versions, e))?
                .flatten()
                .map(|d| d.path())
                .collect();
            kept.sort();
            while kept.len() > VERSIONS_KEPT {
                let oldest = kept.remove(0);
                fs::remove_dir_all(&oldest).map_err(|e| Error::io(&oldest, e))?;
            }
        }
        fs::rename(&incoming, &current).map_err(|e| Error::io(&current, e))?;
        Ok(files_under(&current))
    }

    /// The folder holding an artifact's latest copy.
    pub fn current_dir(&self, entry: &Entry) -> PathBuf {
        self.dir.join(&entry.key).join("current")
    }

    /// What to publish again: the page of a page, the folder of an artifact
    /// made from a type.
    pub fn path_of(&self, entry: &Entry) -> PathBuf {
        let folder = self.current_dir(entry);
        match &entry.page {
            Some(page) if !is_typed(entry) => folder.join(page),
            _ => folder,
        }
    }

    /// Puts back together the copies Relais 0.3.0 and 0.3.1 scattered: each
    /// publish of an artifact made from a type replaced its copy with the one
    /// file published, the others going to `versions`. Runs once. Returns how
    /// many copies were put back together.
    pub fn repair(&self) -> Result<usize> {
        let index_path = self.index_path();
        if !index_path.is_file() {
            return Ok(0);
        }
        let _lock = fsutil::ConfigLock::acquire(&index_path, Duration::from_secs(10))?;
        self.repair_locked()
    }

    fn repair_locked(&self) -> Result<usize> {
        if !self.index_path().is_file() || self.index_version() >= INDEX_VERSION {
            return Ok(0);
        }
        let mut entries = self.load_index()?;
        let mut repaired = 0;
        for entry in entries.iter_mut().filter(|entry| is_typed(entry)) {
            if self.reassemble(entry)? {
                repaired += 1;
            }
        }
        self.save_index(&entries)?;
        Ok(repaired)
    }

    /// Gathers in `current` every file the earlier copies hold, the newest of
    /// each. Returns whether files came back.
    fn reassemble(&self, entry: &mut Entry) -> Result<bool> {
        let home = self.dir.join(&entry.key);
        let current = home.join("current");
        let mut snapshots: Vec<PathBuf> = fs::read_dir(home.join("versions"))
            .map(|dir| dir.flatten().map(|d| d.path()).collect())
            .unwrap_or_default();
        snapshots.sort();
        snapshots.push(current.clone());
        let mut newest: BTreeMap<String, PathBuf> = BTreeMap::new();
        for snapshot in snapshots.iter().filter(|s| s.is_dir()) {
            for file in files_under(snapshot) {
                newest.insert(file.clone(), snapshot.join(&file));
            }
        }
        let before = if current.is_dir() {
            files_under(&current)
        } else {
            Vec::new()
        };
        let after: Vec<String> = newest.keys().cloned().collect();
        if after == before {
            entry.files = after;
            return Ok(false);
        }
        let incoming = home.join(format!(".incoming-{}", std::process::id()));
        if incoming.exists() {
            fs::remove_dir_all(&incoming).map_err(|e| Error::io(&incoming, e))?;
        }
        for (file, source) in &newest {
            link_or_copy(source, &incoming.join(file))?;
        }
        if current.exists() {
            fs::remove_dir_all(&current).map_err(|e| Error::io(&current, e))?;
        }
        fs::rename(&incoming, &current).map_err(|e| Error::io(&current, e))?;
        entry.files = after;
        Ok(true)
    }
}

impl Entry {
    fn is_slug(&self, slug: &str) -> bool {
        self.key == slug || self.slug.as_deref() == Some(slug)
    }
}

/// The page's published path, for the artifacts server.
const PAGE: &str = "index.html";

/// The tool's own name, for a tool of an artifacts server.
fn server_tool(name: &str) -> Option<&str> {
    let (server, tool) = name.strip_prefix("mcp__")?.split_once("__")?;
    server.contains("artifacts").then_some(tool)
}

/// The JSON object a server's answer starts with: the answer itself, a text,
/// or the first of a list of text blocks. Words for Claude may follow it.
fn answer_of(response: &Value) -> Option<Value> {
    match response {
        Value::String(text) => serde_json::Deserializer::from_str(text)
            .into_iter::<Value>()
            .next()?
            .ok()
            .filter(Value::is_object),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block.get("text"))
            .find_map(answer_of),
        Value::Object(map) => match map.get("content") {
            Some(content @ Value::Array(_)) => answer_of(content),
            _ => Some(response.clone()),
        },
        _ => None,
    }
}

/// The seconds a version id starts with.
fn version_time(version: &str) -> Option<i64> {
    version.split('-').next()?.parse().ok()
}

/// `text` with each replacement made in order; `None` when one does not match
/// exactly once, as the server would have refused it on this text.
fn apply_edits(mut text: String, edits: &[(String, String)]) -> Option<String> {
    for (old, new) in edits {
        if old.is_empty() || text.matches(old.as_str()).count() != 1 {
            return None;
        }
        text = text.replacen(old.as_str(), new, 1);
    }
    Some(text)
}

/// Files made of text a tool sent, removed once copied.
struct Staged(PathBuf);

impl Staged {
    fn new(library: &Path) -> Self {
        Staged(library.with_extension(format!("staged-{}", std::process::id())))
    }

    fn write(&self, served: &str, text: &str) -> Result<PathBuf> {
        let path = self.0.join(served);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
        fs::write(&path, text).map_err(|e| Error::io(&path, e))?;
        Ok(path)
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The latest artifact another account published under `title`: the one a
/// new artifact of that title was made again from, after a switch.
fn same_title_elsewhere(entries: &[Entry], key: &str, title: &str, alias: &str) -> Option<String> {
    let title = title.trim();
    entries
        .iter()
        .filter(|e| e.key != key && e.title.trim() == title)
        .filter(|e| e.account.as_deref().is_some_and(|other| other != alias))
        .max_by_key(|e| e.updated)
        .map(|e| e.key.clone())
}

/// An artifact made from a type (a design, slides): its files are data, all
/// kept, published one or a few at a time under a folder (`project/…`).
fn is_typed(entry: &Entry) -> bool {
    entry.type_url.is_some() || entry.page.as_deref().is_some_and(|page| page.contains('/'))
}

/// Every file under `dir`, relative to it, sorted.
fn files_under(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(at) = stack.pop() {
        let Ok(items) = fs::read_dir(&at) else {
            continue;
        };
        for item in items.flatten() {
            let path = item.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(relative) = path.strip_prefix(dir) {
                let parts: Vec<String> = relative
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect();
                found.push(parts.join("/"));
            }
        }
    }
    found.sort();
    found
}

/// Puts `source` at `target` as a hard link, so an unchanged file costs no
/// space, or as a copy where a link cannot be made.
fn link_or_copy(source: &Path, target: &Path) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
    }
    if fs::hard_link(source, target).is_err() {
        fs::copy(source, target).map_err(|e| Error::io(target, e))?;
    }
    Ok(())
}

/// The skill Relais installs for Claude, with the `relais` command it names.
pub fn skill(relais: &str) -> String {
    SKILL.replace("{relais}", relais)
}

const SKILL: &str = r#"---
name: relais-artifacts
description: Use before making or updating an artifact, and whenever an artifact link was published by another Claude account of this Mac or cannot be changed from this one (after a Relais account switch). Relais keeps a local copy of every artifact published here, with its link and its account.
---

# Artifacts kept by Relais

Relais copies every artifact published from this Mac into `~/.relais/artifacts/<id>/current/`, with its link, title, project folder and the account that published it. The copy outlives the temporary folder the page was written in, and a switch to another account.

## Look first

Before making an artifact that may already exist (same subject, same project), list them:

    {relais} artifacts           # newest first: title, account, link
    {relais} artifacts --json    # everything, for a closer look

Update the existing one rather than making a second.

## Update one

Publish with its link (`url`, or its `slug` with the artifacts server's tools) as usual. The active account can do it when it owns the artifact or was given "Can edit" access.

If the publish is refused, or the link cannot be opened, because the artifact belongs to another account, publish the library copy as a new artifact. Find it:

    {relais} artifacts path "<title or link>"

- **A page.** The command prints the page of the latest copy. Read it, make the changes asked for, and publish it without `url`, with `root` set to its `current` folder when the copy has other files.
- **An artifact made from a type** (a design, slides: it has a `typeUrl` in `{relais} artifacts --json`). The command prints the copy's folder, which holds every data file at its published path (`project/…`). Create a new artifact from the same `type_url`, then publish those files to the new link with `root` set to that folder, the way the type's instructions say. With the artifacts server's tools: `create_from_type`, then `publish_files` in patch mode.

Relais records the new link as following the old one. Tell the user the link changed, and why. An artifact published before Relais kept them is not in the library: look for its source in the folder its session wrote it in.

## Before leaving an account

Relais copies what is published from this Mac; a page changed elsewhere, or by a tool it does not know, has no up-to-date copy. When the user is about to switch, or asks to keep their artifacts:

1. List the account's artifacts with the artifacts server's `list_artifacts`, `paged: true`, every page: Relais compares each list with its library.
2. See what lacks a copy: `{relais} artifacts missing`. Only the account that owns an artifact can read it back.
3. For each one of the active account, `list_files`, then `read_file` with `paths`, and put each file, unchanged, at its own path in an empty folder. Leave out the files marked `of_type`. For a page of one file, save the HTML `read_artifact` gives, without the tags around it.
4. `{relais} artifacts keep "<link>" <folder>`.

## Keep the same link

The account that owns an artifact can share it with the user's other accounts, with "Can edit" (the Share button on the page, invite by email). Any of them can then update the same link after a switch. `{relais} list` shows the other accounts' addresses. Suggest it once for an artifact the user shares with other people.

## Not kept

Comments, the page's shared database, its history on claude.ai, and assets uploaded with `asset: true` stay on the server. Upload such assets again when publishing a copy.
"#;

/// Whether `url` is a claude.ai artifact link.
fn is_artifact_link(url: &str) -> bool {
    url.starts_with("https://claude.ai/artifact/")
        || url.starts_with("https://claude.ai/code/artifact/")
}

/// The last part of an artifact link, which names its folder.
fn key_of(url: &str) -> Option<String> {
    if !is_artifact_link(url) {
        return None;
    }
    let last = url
        .split(['?', '#'])
        .next()?
        .trim_end_matches('/')
        .rsplit('/')
        .next()?;
    let valid = !last.is_empty()
        && last.len() <= 64
        && last
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    valid.then(|| last.to_string())
}

/// A path the tool was given: absolute, or relative to the root (`base`) the
/// publish named, falling back to the session's folder.
fn resolve(base: &Path, cwd: Option<&Path>, path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        return path.to_path_buf();
    }
    let in_base = base.join(path);
    match cwd {
        Some(cwd) if !in_base.exists() => cwd.join(path),
        _ => in_base,
    }
}

/// `path` when it stays inside the folder it is joined to: relative, without `..`.
fn safe_relative(path: &str) -> Option<String> {
    let path = Path::new(path);
    if path.as_os_str().is_empty() {
        return None;
    }
    let parts: Option<Vec<String>> = path
        .components()
        .map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            Component::CurDir => Some(String::new()),
            _ => None,
        })
        .collect();
    let parts: Vec<String> = parts?.into_iter().filter(|p| !p.is_empty()).collect();
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// The `files` of a publish as (published path, source path): a map of
/// published path to a path or `{from}`, or a list of paths published as
/// spelled. Files another artifact supplies server side are left out.
fn supporting_files(input: &Value) -> Vec<(String, String)> {
    match input.get("files") {
        Some(Value::Object(map)) => map
            .iter()
            .filter_map(|(served, source)| match source {
                Value::String(from) => Some((served.clone(), from.clone())),
                Value::Object(spec) => spec
                    .get("from")
                    .and_then(Value::as_str)
                    .map(|from| (served.clone(), from.to_string())),
                _ => None,
            })
            .collect(),
        Some(Value::Array(list)) => list
            .iter()
            .filter_map(|item| item.get("path").and_then(Value::as_str))
            .map(|path| (path.to_string(), path.to_string()))
            .collect(),
        _ => Vec::new(),
    }
}

/// The text of a page's `<title>`, when it has one.
fn html_title(page: &Path) -> Option<String> {
    let text = fs::read_to_string(page).ok()?;
    let lower = text.to_lowercase();
    let start = lower.find("<title>")? + "<title>".len();
    let end = start + lower[start..].find("</title>")?;
    let title = text[start..end].trim();
    (!title.is_empty()).then(|| title.to_string())
}

/// The registered account behind the session: its id, its email, then its profile.
fn registry_account<'a>(
    registry: &'a Registry,
    publisher: &Publisher,
) -> Option<&'a crate::registry::Account> {
    let by_uuid = publisher.account_uuid.as_deref().and_then(|uuid| {
        registry.accounts.iter().find(|a| {
            a.account_uuid
                .as_deref()
                .is_some_and(|known| known.eq_ignore_ascii_case(uuid))
        })
    });
    let by_email = || {
        publisher.email.as_deref().and_then(|email| {
            registry.accounts.iter().find(|a| {
                a.email
                    .as_deref()
                    .is_some_and(|known| known.eq_ignore_ascii_case(email))
            })
        })
    };
    by_uuid
        .or_else(by_email)
        .or_else(|| registry.find_by_config_dir(publisher.config_dir.as_deref()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Account;

    struct Setup {
        _root: tempfile::TempDir,
        library: Library,
        registry: Registry,
        work: PathBuf,
    }

    fn setup() -> Setup {
        let root = tempfile::tempdir().unwrap();
        let layout = Layout::for_home(root.path());
        let work = root.path().join("scratch");
        fs::create_dir_all(&work).unwrap();
        let mut registry = Registry::default();
        registry
            .add(Account {
                alias: "work".into(),
                email: Some("work@example.com".into()),
                account_uuid: Some("00000000-0000-4000-8000-000000000001".into()),
                org_id: None,
                config_dir: Some(root.path().join(".relais/accounts/work/claude")),
                chrome_profile: None,
                color: None,
            })
            .unwrap();
        registry
            .add(Account {
                alias: "main".into(),
                email: Some("main@example.com".into()),
                account_uuid: Some("00000000-0000-4000-8000-000000000002".into()),
                org_id: None,
                config_dir: None,
                chrome_profile: None,
                color: None,
            })
            .unwrap();
        Setup {
            library: Library::new(&layout),
            _root: root,
            registry,
            work,
        }
    }

    fn publish(input: Value, url: &str, title: &str, cwd: &Path) -> Value {
        json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Artifact",
            "cwd": cwd,
            "tool_input": input,
            "tool_response": {
                "url": url,
                "artifact_id": "5248c593-0000-4000-8000-000000000000",
                "title": title,
                "owned": true,
                "version": "1794409840-6018",
                "updated": false,
            },
        })
    }

    fn by_uuid(uuid: &str) -> Publisher {
        Publisher {
            account_uuid: Some(uuid.into()),
            ..Publisher::default()
        }
    }

    const WORK: &str = "00000000-0000-4000-8000-000000000001";
    const PAGE_URL: &str = "https://claude.ai/artifact/BAKyKCdvQkXZD6ya9PpSar";

    #[test]
    fn a_published_page_and_its_files_are_copied_and_indexed() {
        let s = setup();
        let page = s.work.join("report.html");
        fs::write(
            &page,
            "<title>Weekly report</title><img src=\"img/chart.png\">",
        )
        .unwrap();
        fs::create_dir_all(s.work.join("img")).unwrap();
        fs::write(s.work.join("img/chart.png"), [1, 2, 3]).unwrap();
        let input = json!({"file_path": page, "files": {"img/chart.png": "img/chart.png"}, "icon": "chart"});
        let project = Path::new("/projects/example");

        let entry = s
            .library
            .record(
                &s.registry,
                &publish(input, PAGE_URL, "Weekly report", project),
                &by_uuid(WORK),
                100,
            )
            .unwrap()
            .expect("the publish is recorded");

        assert_eq!(entry.key, "BAKyKCdvQkXZD6ya9PpSar");
        assert_eq!(entry.title, "Weekly report");
        assert_eq!(entry.account.as_deref(), Some("work"));
        assert_eq!(entry.email.as_deref(), Some("work@example.com"));
        assert_eq!(entry.project.as_deref(), Some("/projects/example"));
        assert_eq!(entry.icon.as_deref(), Some("chart"));
        assert_eq!(entry.page.as_deref(), Some("report.html"));
        let copy = s.library.current_dir(&entry);
        assert!(fs::read_to_string(copy.join("report.html"))
            .unwrap()
            .contains("Weekly report"));
        assert_eq!(fs::read(copy.join("img/chart.png")).unwrap(), vec![1, 2, 3]);
        assert_eq!(s.library.list().unwrap(), vec![entry]);
    }

    #[test]
    fn the_files_are_found_against_the_root_when_one_is_given() {
        let s = setup();
        let root = s.work.join("site");
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(root.join("index.html"), "<p>home</p>").unwrap();
        fs::write(root.join("data/rows.json"), "[]").unwrap();
        let input = json!({"file_path": root.join("index.html"), "root": "site", "files": {"data/rows.json": "data/rows.json"}});

        let entry = s
            .library
            .record(
                &s.registry,
                &publish(input, PAGE_URL, "Site", &s.work),
                &by_uuid(WORK),
                100,
            )
            .unwrap()
            .unwrap();

        let copy = s.library.current_dir(&entry);
        assert_eq!(
            fs::read_to_string(copy.join("index.html")).unwrap(),
            "<p>home</p>"
        );
        assert_eq!(
            fs::read_to_string(copy.join("data/rows.json")).unwrap(),
            "[]"
        );
    }

    #[test]
    fn publishing_again_keeps_the_earlier_copies_up_to_a_limit() {
        let s = setup();
        let page = s.work.join("page.html");
        for n in 0..(VERSIONS_KEPT + 3) {
            fs::write(&page, format!("<p>{n}</p>")).unwrap();
            let mut event = publish(
                json!({"file_path": page, "url": PAGE_URL}),
                PAGE_URL,
                "Page",
                &s.work,
            );
            event["tool_response"]["version"] = json!(format!("v{n}"));
            s.library
                .record(&s.registry, &event, &by_uuid(WORK), 100 + n as i64)
                .unwrap();
        }

        let entry = s.library.find(PAGE_URL).unwrap().unwrap();
        assert_eq!(entry.publishes, (VERSIONS_KEPT + 3) as u32);
        assert_eq!(entry.created, 100);
        let latest = format!("<p>{}</p>", VERSIONS_KEPT + 2);
        assert_eq!(
            fs::read_to_string(s.library.current_dir(&entry).join("page.html")).unwrap(),
            latest
        );
        let versions = fs::read_dir(s.library.dir().join(&entry.key).join("versions"))
            .unwrap()
            .count();
        assert_eq!(versions, VERSIONS_KEPT);
    }

    #[test]
    fn a_copy_published_again_from_another_account_follows_the_old_link() {
        let s = setup();
        let page = s.work.join("plan.html");
        fs::write(&page, "<p>plan</p>").unwrap();
        let first = s
            .library
            .record(
                &s.registry,
                &publish(json!({"file_path": page}), PAGE_URL, "Plan", &s.work),
                &by_uuid(WORK),
                100,
            )
            .unwrap()
            .unwrap();
        let copy = s.library.current_dir(&first).join("plan.html");
        let other = "https://claude.ai/code/artifact/7c39b1c4-5575-4be1-9d24-a963c66ff53d";

        let second = s
            .library
            .record(
                &s.registry,
                &publish(json!({"file_path": copy}), other, "Plan", &s.work),
                &Publisher::default(),
                200,
            )
            .unwrap()
            .unwrap();

        assert_eq!(second.key, "7c39b1c4-5575-4be1-9d24-a963c66ff53d");
        assert_eq!(second.continues.as_deref(), Some(first.key.as_str()));
        assert_eq!(
            second.account.as_deref(),
            Some("main"),
            "no variable: the default profile"
        );
        assert_eq!(s.library.list().unwrap()[0].key, second.key);
    }

    #[test]
    fn the_same_content_published_from_elsewhere_follows_the_old_link_too() {
        let s = setup();
        let page = s.work.join("plan.html");
        fs::write(&page, "<p>plan</p>").unwrap();
        s.library
            .record(
                &s.registry,
                &publish(json!({"file_path": page}), PAGE_URL, "Plan", &s.work),
                &by_uuid(WORK),
                100,
            )
            .unwrap();
        let elsewhere = s.work.join("again.html");
        fs::write(&elsewhere, "<p>plan</p>").unwrap();
        let other = "https://claude.ai/artifact/QKN21svewxgyPb6SYRqWnd";

        let second = s
            .library
            .record(
                &s.registry,
                &publish(json!({"file_path": elsewhere}), other, "Plan", &s.work),
                &by_uuid(WORK),
                200,
            )
            .unwrap()
            .unwrap();

        assert_eq!(second.continues.as_deref(), Some("BAKyKCdvQkXZD6ya9PpSar"));
    }

    #[test]
    fn anything_but_a_successful_publish_is_ignored() {
        let s = setup();
        let page = s.work.join("p.html");
        fs::write(&page, "<p>p</p>").unwrap();
        let mut read = publish(
            json!({"action": "read", "url": PAGE_URL}),
            PAGE_URL,
            "P",
            &s.work,
        );
        read["tool_response"] = json!({"file_read": {"url": PAGE_URL}});
        let mut failed = publish(json!({"file_path": page}), PAGE_URL, "P", &s.work);
        failed["tool_response"] = json!("Refused: the edit did not apply");
        let mut other_tool = publish(json!({"file_path": page}), PAGE_URL, "P", &s.work);
        other_tool["tool_name"] = json!("Write");
        let asset = publish(
            json!({"file_path": page, "url": PAGE_URL, "asset": true}),
            PAGE_URL,
            "P",
            &s.work,
        );

        for event in [read, failed, other_tool, asset] {
            assert_eq!(
                s.library
                    .record(&s.registry, &event, &by_uuid(WORK), 100)
                    .unwrap(),
                None
            );
        }
        assert!(s.library.list().unwrap().is_empty());
    }

    #[test]
    fn a_file_outside_the_copy_is_never_written() {
        let s = setup();
        let page = s.work.join("p.html");
        fs::write(&page, "<p>p</p>").unwrap();
        fs::write(s.work.join("secret.txt"), "x").unwrap();
        let input = json!({"file_path": page, "files": {"../../escape.txt": "secret.txt", "/etc/escape.txt": "secret.txt"}});

        let entry = s
            .library
            .record(
                &s.registry,
                &publish(input, PAGE_URL, "P", &s.work),
                &by_uuid(WORK),
                100,
            )
            .unwrap()
            .unwrap();

        assert_eq!(entry.files, vec!["p.html".to_string()]);
        assert!(!s.library.dir().join("escape.txt").exists());
        assert!(!s
            .library
            .dir()
            .parent()
            .unwrap()
            .join("escape.txt")
            .exists());
    }

    #[test]
    fn a_type_created_without_a_file_is_recorded_with_its_link() {
        let s = setup();
        let mut event = publish(
            json!({"type_url": "https://claude.ai/artifact/QKN21svewxgyPb6SYRqWnd", "title": "Deck"}),
            PAGE_URL,
            "Deck",
            &s.work,
        );
        event["tool_response"]["created_from_type"] = json!(true);

        let entry = s
            .library
            .record(&s.registry, &event, &by_uuid(WORK), 100)
            .unwrap()
            .unwrap();

        assert_eq!(
            entry.type_url.as_deref(),
            Some("https://claude.ai/artifact/QKN21svewxgyPb6SYRqWnd")
        );
        assert!(entry.files.is_empty());
        assert_eq!(entry.page, None);
    }

    const TYPE_URL: &str = "https://claude.ai/artifact/QKN21svewxgyPb6SYRqWnd";

    /// A design made from a type, as Claude publishes it: created first, then
    /// one data file at a time, each with the folder that holds them as `root`.
    fn publish_design_files(s: &Setup, files: &[(&str, &str)], start: i64) -> Entry {
        let root = s.work.join("canvas");
        s.library
            .record(
                &s.registry,
                &publish(
                    json!({"type_url": TYPE_URL, "title": "Design"}),
                    PAGE_URL,
                    "Design",
                    &s.work,
                ),
                &by_uuid(WORK),
                start,
            )
            .unwrap();
        let mut last = None;
        for (n, (path, content)) in files.iter().enumerate() {
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, content).unwrap();
            let input = json!({"url": PAGE_URL, "file_path": file, "root": root});
            last = s
                .library
                .record(
                    &s.registry,
                    &publish(input, PAGE_URL, "Design", &s.work),
                    &by_uuid(WORK),
                    start + 1 + n as i64,
                )
                .unwrap();
        }
        last.unwrap()
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut found = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(at) = stack.pop() {
            for item in fs::read_dir(&at).unwrap().flatten() {
                let path = item.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    found.push(
                        path.strip_prefix(dir)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
            }
        }
        found.sort();
        found
    }

    #[test]
    fn a_design_published_file_by_file_keeps_every_file() {
        let s = setup();

        let entry = publish_design_files(
            &s,
            &[
                ("project/canvas.json", "{}"),
                ("project/Main.dc.html", "main"),
                ("project/Phone.dc.html", "phone"),
                ("project/canvas.json", "{\"screens\":2}"),
            ],
            100,
        );

        let copy = s.library.current_dir(&entry);
        assert_eq!(
            files_in(&copy),
            vec![
                "project/Main.dc.html",
                "project/Phone.dc.html",
                "project/canvas.json"
            ]
        );
        assert_eq!(
            fs::read_to_string(copy.join("project/canvas.json")).unwrap(),
            "{\"screens\":2}"
        );
        assert_eq!(entry.files, files_in(&copy));
        assert_eq!(s.library.path_of(&entry), copy, "a design is its folder");
    }

    #[test]
    fn an_earlier_copy_never_changes_when_a_file_is_published_again() {
        let s = setup();
        let entry = publish_design_files(
            &s,
            &[
                ("project/Main.dc.html", "first"),
                ("project/Main.dc.html", "second"),
            ],
            100,
        );

        let versions = s.library.dir().join(&entry.key).join("versions");
        let earlier: Vec<String> = fs::read_dir(&versions)
            .unwrap()
            .flatten()
            .filter_map(|v| fs::read_to_string(v.path().join("project/Main.dc.html")).ok())
            .collect();
        assert_eq!(earlier, vec!["first".to_string()]);
    }

    #[test]
    fn a_file_published_as_removed_leaves_the_copy() {
        let s = setup();
        publish_design_files(
            &s,
            &[
                ("project/Old.dc.html", "old"),
                ("project/New.dc.html", "new"),
            ],
            100,
        );
        let root = s.work.join("canvas");
        let input = json!({"url": PAGE_URL, "file_path": root.join("project/New.dc.html"),
                           "root": root, "files": {"project/Old.dc.html": null}});

        let entry = s
            .library
            .record(
                &s.registry,
                &publish(input, PAGE_URL, "Design", &s.work),
                &by_uuid(WORK),
                200,
            )
            .unwrap()
            .unwrap();

        assert_eq!(
            files_in(&s.library.current_dir(&entry)),
            vec!["project/New.dc.html"]
        );
    }

    #[test]
    fn a_page_keeps_its_files_and_drops_the_page_it_replaced() {
        let s = setup();
        let first = s.work.join("e2.html");
        fs::write(&first, "<p>one</p>").unwrap();
        fs::create_dir_all(s.work.join("img")).unwrap();
        fs::write(s.work.join("img/chart.png"), [1]).unwrap();
        s.library
            .record(
                &s.registry,
                &publish(
                    json!({"file_path": first, "files": {"img/chart.png": "img/chart.png"}}),
                    PAGE_URL,
                    "Report",
                    &s.work,
                ),
                &by_uuid(WORK),
                100,
            )
            .unwrap();
        let second = s.work.join("e2v3.html");
        fs::write(&second, "<p>two</p>").unwrap();

        let entry = s
            .library
            .record(
                &s.registry,
                &publish(
                    json!({"file_path": second, "url": PAGE_URL}),
                    PAGE_URL,
                    "Report",
                    &s.work,
                ),
                &by_uuid(WORK),
                200,
            )
            .unwrap()
            .unwrap();

        let copy = s.library.current_dir(&entry);
        assert_eq!(files_in(&copy), vec!["e2v3.html", "img/chart.png"]);
        assert_eq!(entry.page.as_deref(), Some("e2v3.html"));
        assert_eq!(s.library.path_of(&entry), copy.join("e2v3.html"));
    }

    #[test]
    fn a_design_scattered_by_an_earlier_version_is_put_back_together() {
        let s = setup();
        // What Relais 0.3.0 left: each publish replaced the copy with its one file.
        let home = s.library.dir().join("XgxxZqZoJba5X1o8X8146P");
        for (dir, path, content) in [
            ("versions/000000000101-v1", "project/canvas.json", "old"),
            ("versions/000000000102-v2", "project/Main.dc.html", "main"),
            (
                "versions/000000000103-v3",
                "project/Formes.dc.html",
                "formes",
            ),
            ("current", "project/canvas.json", "new"),
        ] {
            let file = home.join(dir).join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, content).unwrap();
        }
        let scattered = json!({"version": 1, "artifacts": [{
            "key": "XgxxZqZoJba5X1o8X8146P",
            "url": "https://claude.ai/artifact/XgxxZqZoJba5X1o8X8146P",
            "title": "Design", "typeUrl": TYPE_URL, "page": "project/canvas.json",
            "files": ["project/canvas.json"], "created": 100, "updated": 104, "publishes": 4
        }, {
            "key": "BAKyKCdvQkXZD6ya9PpSar", "url": PAGE_URL, "title": "Page",
            "page": "p.html", "files": ["p.html"], "created": 100, "updated": 100, "publishes": 1
        }]});
        fs::create_dir_all(s.library.dir().join("BAKyKCdvQkXZD6ya9PpSar/current")).unwrap();
        fs::write(
            s.library
                .dir()
                .join("BAKyKCdvQkXZD6ya9PpSar/current/p.html"),
            "p",
        )
        .unwrap();
        fs::write(s.library.dir().join("index.json"), scattered.to_string()).unwrap();

        assert_eq!(s.library.repair().unwrap(), 1);

        let entry = s.library.find("XgxxZqZoJba5X1o8X8146P").unwrap().unwrap();
        let copy = s.library.current_dir(&entry);
        assert_eq!(
            files_in(&copy),
            vec![
                "project/Formes.dc.html",
                "project/Main.dc.html",
                "project/canvas.json"
            ]
        );
        assert_eq!(
            fs::read_to_string(copy.join("project/canvas.json")).unwrap(),
            "new"
        );
        assert_eq!(entry.files, files_in(&copy));
        assert_eq!(s.library.repair().unwrap(), 0, "once is enough");
    }

    #[test]
    fn an_artifact_made_again_under_its_title_on_another_account_follows_the_old_one() {
        let s = setup();
        let old = publish_design_files(&s, &[("project/Main.dc.html", "main")], 100);
        let again = |title: &str, url: &str, uuid: &str, at: i64| {
            s.library
                .record(
                    &s.registry,
                    &publish(
                        json!({"type_url": TYPE_URL, "title": title}),
                        url,
                        title,
                        &s.work,
                    ),
                    &by_uuid(uuid),
                    at,
                )
                .unwrap()
                .unwrap()
        };
        const MAIN: &str = "00000000-0000-4000-8000-000000000002";

        let moved = again(
            "Design",
            "https://claude.ai/artifact/DTXxA52ansqaBNe7qD2StQ",
            MAIN,
            200,
        );
        let other = again(
            "Another",
            "https://claude.ai/artifact/QKDhu6iJXdLDxLnUKFdXDY",
            MAIN,
            300,
        );
        again(
            "Notes",
            "https://claude.ai/artifact/W2HqgEQyDEuLm1n2b3v4c5",
            WORK,
            400,
        );
        let twin = again(
            "Notes",
            "https://claude.ai/artifact/MpqTCc8rPzKijyvAtCjL2f",
            WORK,
            500,
        );

        assert_eq!(moved.continues.as_deref(), Some(old.key.as_str()));
        assert_eq!(other.continues, None);
        assert_eq!(
            twin.continues, None,
            "the same account makes its own artifacts"
        );
    }

    #[test]
    fn find_matches_a_title_a_link_or_a_key() {
        let s = setup();
        let page = s.work.join("p.html");
        fs::write(&page, "<p>p</p>").unwrap();
        s.library
            .record(
                &s.registry,
                &publish(
                    json!({"file_path": page}),
                    PAGE_URL,
                    "Quarterly Review",
                    &s.work,
                ),
                &by_uuid(WORK),
                100,
            )
            .unwrap();

        for query in ["quarterly", PAGE_URL, "BAKyKCdvQkXZD6ya9PpSar"] {
            assert_eq!(
                s.library.find(query).unwrap().unwrap().key,
                "BAKyKCdvQkXZD6ya9PpSar",
                "{query}"
            );
        }
        assert_eq!(s.library.find("nothing like it").unwrap(), None);
    }

    const SLUG: &str = "5248c593-0000-4000-8000-000000000000";

    /// An event of the artifacts server's tools, whose answer is a list of
    /// text blocks: JSON first, then words for Claude.
    fn mcp(tool: &str, input: Value, answer: Value) -> Value {
        json!({
            "hook_event_name": "PostToolUse",
            "tool_name": format!("mcp__claude-artifacts__{tool}"),
            "cwd": "/projects/example",
            "tool_input": input,
            "tool_response": [
                {"type": "text", "text": answer.to_string()},
                {"type": "text", "text": "Words for Claude."},
            ],
        })
    }

    fn answer(version: &str, files: usize) -> Value {
        json!({"url": PAGE_URL, "slug": SLUG, "title": "Site", "version": version,
            "own_file_count": files, "history": [version], "read": "owner"})
    }

    fn keep_event(s: &Setup, event: &Value, now: i64) -> Entry {
        s.library
            .record(&s.registry, event, &by_uuid(WORK), now)
            .unwrap()
            .expect("the publish is recorded")
    }

    fn held(s: &Setup, entry: &Entry, file: &str) -> String {
        fs::read_to_string(s.library.current_dir(entry).join(file)).unwrap()
    }

    fn site(s: &Setup) -> Entry {
        fs::write(s.work.join("home.html"), "<p>one two</p>").unwrap();
        fs::write(s.work.join("a.css"), "a{}").unwrap();
        let input = json!({"title": "Site", "icon": "map", "files": [
            {"as": "index.html", "path": s.work.join("home.html")},
            {"as": "css/a.css", "path": s.work.join("a.css")}]});
        keep_event(s, &mcp("publish_files", input, answer("100-a", 2)), 100)
    }

    #[test]
    fn files_published_through_the_server_are_kept_at_their_served_paths() {
        let s = setup();
        let entry = site(&s);

        assert_eq!(entry.title, "Site");
        assert_eq!(entry.account.as_deref(), Some("work"));
        assert_eq!(entry.page.as_deref(), Some("index.html"));
        assert_eq!(entry.files, vec!["css/a.css", "index.html"]);
        assert_eq!(held(&s, &entry, "css/a.css"), "a{}");
        assert!(entry.missing.is_empty(), "{:?}", entry.missing);
        assert!(s.library.without_copy("work").unwrap().is_empty());
    }

    #[test]
    fn a_republish_removes_replaces_and_keeps_like_the_server() {
        let s = setup();
        site(&s);
        fs::write(s.work.join("b.css"), "b{}").unwrap();
        let input = json!({"slug": SLUG, "base_version": "100-a", "remove": ["css/a.css"],
            "files": [{"as": "css/b.css", "path": s.work.join("b.css")}]});
        let entry = keep_event(&s, &mcp("publish_files", input, answer("200-b", 2)), 200);
        assert_eq!(entry.files, vec!["css/b.css", "index.html"]);
        assert_eq!(entry.page.as_deref(), Some("index.html"));
        assert!(entry.missing.is_empty());

        let input = json!({"slug": SLUG, "base_version": "200-b", "mode": "replace",
            "files": [{"as": "index.html", "path": s.work.join("home.html")}]});
        let entry = keep_event(&s, &mcp("publish_files", input, answer("300-c", 1)), 300);
        assert_eq!(entry.files, vec!["index.html"]);
    }

    #[test]
    fn a_whole_page_sent_as_text_is_kept() {
        let s = setup();
        let input = json!({"title": "Site", "content": "<!DOCTYPE html><p>text</p>"});
        let entry = keep_event(&s, &mcp("publish_version", input, answer("100-a", 1)), 100);

        assert_eq!(held(&s, &entry, "index.html"), "<!DOCTYPE html><p>text</p>");
        assert_eq!(entry.source, None);
        assert!(entry.missing.is_empty());
    }

    #[test]
    fn an_edit_is_applied_to_the_copy_it_was_made_on() {
        let s = setup();
        site(&s);
        let edit = |base: &str, path: Option<&str>, old: &str, new: &str| {
            let mut input = json!({"slug": SLUG, "base_version": base,
                "edits": [{"old_text": old, "new_text": new}]});
            if let Some(path) = path {
                input["path"] = json!(path);
            }
            input
        };
        let event = mcp(
            "edit_version",
            edit("100-a", None, "two", "three"),
            answer("200-b", 2),
        );
        let entry = keep_event(&s, &event, 200);
        assert_eq!(held(&s, &entry, "index.html"), "<p>one three</p>");
        let event = mcp(
            "edit_version",
            edit("200-b", Some("css/a.css"), "a", "b"),
            answer("300-c", 2),
        );
        let entry = keep_event(&s, &event, 300);
        assert_eq!(held(&s, &entry, "css/a.css"), "b{}");
        assert!(entry.missing.is_empty());

        let entry = keep_event(&s, &event, 301);
        assert!(entry.missing.is_empty(), "heard twice");

        // Made on a version this Mac never saw: the copy is not the page.
        let event = mcp(
            "edit_version",
            edit("350-x", None, "one", "1"),
            answer("400-d", 2),
        );
        let entry = keep_event(&s, &event, 400);
        assert_eq!(held(&s, &entry, "index.html"), "<p>one three</p>");
        assert!(!entry.missing.is_empty());
        assert_eq!(s.library.without_copy("work").unwrap().len(), 1);
    }

    #[test]
    fn a_publish_whose_files_are_gone_or_unknown_is_told_as_missing() {
        let s = setup();
        let input = json!({"slug": SLUG, "base_version": "50-z",
            "files": [{"as": "index.html", "path": s.work.join("gone.html")}]});
        let entry = keep_event(&s, &mcp("publish_files", input, answer("100-a", 4)), 100);
        assert_eq!(entry.missing, vec!["*", "index.html"]);

        // Every file sent again makes the copy whole.
        fs::write(s.work.join("home.html"), "<p>all</p>").unwrap();
        let input = json!({"slug": SLUG, "base_version": "100-a", "mode": "replace",
            "files": [{"as": "index.html", "path": s.work.join("home.html")}]});
        let entry = keep_event(&s, &mcp("publish_files", input, answer("200-b", 1)), 200);
        assert!(entry.missing.is_empty(), "{:?}", entry.missing);
    }

    #[test]
    fn an_artifact_made_from_a_type_through_the_server_keeps_every_file() {
        let s = setup();
        let made = json!({"url": PAGE_URL, "slug": SLUG, "title": "Board", "version": "100-a"});
        let entry = keep_event(
            &s,
            &mcp("create_from_type", json!({"slug": "type-1"}), made),
            100,
        );
        assert!(entry.type_url.is_some());
        for (n, file) in ["project/a.json", "project/b.json"].iter().enumerate() {
            fs::write(s.work.join("part.json"), file).unwrap();
            let base = ["100-a", "101-b"][n];
            let version = ["101-b", "102-c"][n];
            let input = json!({"slug": SLUG, "base_version": base, "mode": "patch",
                "files": [{"as": file, "path": s.work.join("part.json")}]});
            keep_event(
                &s,
                &mcp("publish_files", input, answer(version, n + 1)),
                101 + n as i64,
            );
        }
        let entry = s.library.find(PAGE_URL).unwrap().unwrap();
        assert_eq!(entry.files, vec!["project/a.json", "project/b.json"]);
        assert!(entry.missing.is_empty(), "{:?}", entry.missing);
    }

    #[test]
    fn a_listing_tells_which_pages_have_no_copy() {
        let s = setup();
        site(&s);
        let other = "https://claude.ai/artifact/GLiMJZUoZoiExtcR3FvAcc";
        let theirs = "https://claude.ai/artifact/XgxxZqZoJba5X1o8X8146P";
        let list = |version: &str| {
            mcp(
                "list_artifacts",
                json!({}),
                json!({"artifacts": [
                    {"slug": SLUG, "url": PAGE_URL, "title": "Site", "version": version, "rel": "mine"},
                    {"slug": "s2", "url": other, "title": "Older", "version": "90-b", "rel": "mine"},
                    {"slug": "s3", "url": theirs, "title": "Theirs", "version": "90-c", "rel": "shared"},
                ]}),
            )
        };
        let titles = |s: &Setup| -> Vec<String> {
            let found = s.library.without_copy("work").unwrap();
            found.into_iter().map(|e| e.title).collect()
        };
        s.library
            .record(&s.registry, &list("100-a"), &by_uuid(WORK), 200)
            .unwrap();
        assert_eq!(titles(&s), vec!["Older"]);
        assert!(s.library.without_copy("main").unwrap().is_empty());

        // Changed since from elsewhere: the copy is out of date.
        s.library
            .record(&s.registry, &list("150-q"), &by_uuid(WORK), 200)
            .unwrap();
        assert_eq!(titles(&s).len(), 2);
    }

    #[test]
    fn a_publishing_tool_relais_does_not_know_is_told_not_ignored() {
        let s = setup();
        let event = mcp("publish_someday", json!({}), answer("100-a", 1));
        s.library
            .record(&s.registry, &event, &by_uuid(WORK), 100)
            .unwrap();

        assert_eq!(s.library.without_copy("work").unwrap().len(), 1);
    }

    #[test]
    fn a_page_read_back_is_kept_whole() {
        let s = setup();
        let event = mcp("publish_someday", json!({}), answer("100-a", 2));
        s.library
            .record(&s.registry, &event, &by_uuid(WORK), 100)
            .unwrap();
        let folder = s.work.join("read");
        fs::create_dir_all(folder.join("css")).unwrap();
        fs::write(folder.join("index.html"), "<p>back</p>").unwrap();
        fs::write(folder.join("css/a.css"), "a{}").unwrap();

        let entry = s.library.keep(PAGE_URL, &folder, 200).unwrap().unwrap();

        assert_eq!(entry.files, vec!["css/a.css", "index.html"]);
        assert_eq!(entry.account.as_deref(), Some("work"));
        assert_eq!(
            s.library.path_of(&entry),
            s.library.current_dir(&entry).join("index.html")
        );
        assert!(s.library.without_copy("work").unwrap().is_empty());
        assert!(s
            .library
            .keep("https://claude.ai/artifact/unknown", &folder, 200)
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_deleted_page_is_no_longer_told_as_missing() {
        let s = setup();
        let event = mcp("publish_someday", json!({}), answer("100-a", 2));
        s.library
            .record(&s.registry, &event, &by_uuid(WORK), 100)
            .unwrap();
        let event = mcp(
            "delete_artifact",
            json!({"slug": SLUG}),
            json!({"deleted": true}),
        );
        s.library
            .record(&s.registry, &event, &by_uuid(WORK), 200)
            .unwrap();

        assert!(s.library.without_copy("work").unwrap().is_empty());
    }
}
