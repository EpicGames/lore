// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! The lexical rules a versioned symbolic link's target text must pass, and the resolution of
//! that text against the revision's tree, as the versioned symbolic links proposal fixes them.
//! Stored text is only ever relative and `/`-separated, with every `..` ahead of every name and
//! no more `..` than the link's depth, so the operating system and Lore always resolve it to the
//! same place. Nothing here follows a link on disk: a link read from disk contributes its text,
//! and resolution walks the tree.

use std::fmt::Display;
use std::path::Path;
use std::sync::Arc;

use crate::repository::DOT_LOREIGNORE;
use crate::repository::DOT_URCIGNORE;
use crate::repository::RepositoryContext;
use crate::repository::is_reserved_node_name;
use crate::state::State;
use crate::util::path::RelativePath;
use crate::util::path::resolves_elsewhere;

/// The most bytes of UTF-8 a symbolic link's target text may hold: 1023, which with a NUL fits
/// macOS's `PATH_MAX` of 1024 bytes.
pub const MAX_SYMLINK_TEXT_BYTES: usize = 1023;

/// The most symbolic links a resolution follows, the one being resolved included. Every
/// platform's own limit is higher: 40 on Linux, 32 on macOS, 63 reparse points on Windows.
pub const MAX_SYMLINK_HOPS: usize = 16;

/// Why a symbolic link's target text is invalid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkTextError {
    /// The text is absolute: it opens with `/`, a drive designator or a prefix component.
    NotRelative,
    /// The text holds an empty or `.` component besides a lone `.`, or ends in `/`.
    EmptyComponent,
    /// A `..` follows a name, so no lexical pass can resolve the text to the place the operating
    /// system resolves it to.
    ParentAfterName,
    /// The text climbs past the link's boundary: more `..` than the link's depth.
    ClimbsPastBoundary,
    /// A component is a reserved node name: `.lore` or `.urc`, a short name or a stream suffix.
    ReservedNodeName,
    /// A component resolves elsewhere on some platform: a drive letter, a `\`, a trailing dot
    /// or a `$` stream type.
    ResolvesElsewhere,
    /// A component names a device Windows reserves in every directory.
    DeviceName,
    /// The text holds a control character, U+0000 to U+001F or U+007F.
    ControlCharacter,
    /// The text is longer than [`MAX_SYMLINK_TEXT_BYTES`] bytes.
    TooLong,
}

impl Display for LinkTextError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self {
            Self::NotRelative => "target text is not relative",
            Self::EmptyComponent => "target text holds an empty or '.' component or a trailing '/'",
            Self::ParentAfterName => "target text holds '..' after a name",
            Self::ClimbsPastBoundary => "target text climbs past the link's boundary",
            Self::ReservedNodeName => "target text names a reserved node name",
            Self::ResolvesElsewhere => "target text names a path some platform resolves elsewhere",
            Self::DeviceName => "target text names a Windows device",
            Self::ControlCharacter => "target text holds a control character",
            Self::TooLong => "target text is over the length limit",
        };
        f.write_str(reason)
    }
}

/// Whether `text` is valid target text for a symbolic link at `depth` directories below its
/// boundary: relative and `/`-separated, every `..` ahead of every name and no more `..` than
/// `depth`, and every name one a node may carry on every platform. A lone `.` is valid.
pub fn validate_link_text(text: &str, depth: usize) -> Result<(), LinkTextError> {
    if text.len() > MAX_SYMLINK_TEXT_BYTES {
        return Err(LinkTextError::TooLong);
    }
    if text.bytes().any(|byte| byte <= 0x1F || byte == 0x7F) {
        return Err(LinkTextError::ControlCharacter);
    }
    if text == "." {
        return Ok(());
    }
    if text.starts_with('/') || text.starts_with('\\') {
        return Err(LinkTextError::NotRelative);
    }
    let mut parents = 0usize;
    let mut seen_name = false;
    for component in text.split('/') {
        if component.is_empty() || component == "." {
            return Err(LinkTextError::EmptyComponent);
        }
        if component == ".." {
            if seen_name {
                return Err(LinkTextError::ParentAfterName);
            }
            parents += 1;
            continue;
        }
        if component.starts_with('/') || component.starts_with('\\') {
            return Err(LinkTextError::NotRelative);
        }
        seen_name = true;
        if is_reserved_node_name(component) {
            return Err(LinkTextError::ReservedNodeName);
        }
        if resolves_elsewhere(component) {
            return Err(LinkTextError::ResolvesElsewhere);
        }
        if is_windows_device_name(component) {
            return Err(LinkTextError::DeviceName);
        }
    }
    if parents > depth {
        return Err(LinkTextError::ClimbsPastBoundary);
    }
    Ok(())
}

/// Whether `name` is one Windows reserves for a device in every directory: `CON`, `PRN`, `AUX`,
/// `NUL`, `COM1` to `COM9`, `COM¹` to `COM³`, `LPT1` to `LPT9` and `LPT¹` to `LPT³`, in any case
/// and with or without an extension.
pub fn is_windows_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    if stem.is_empty() {
        return false;
    }
    let folded: String = stem.chars().flat_map(char::to_lowercase).collect();
    const DEVICES: [&str; 28] = [
        "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
        "com9", "com¹", "com²", "com³", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7",
        "lpt8", "lpt9", "lpt¹", "lpt²", "lpt³",
    ];
    DEVICES.contains(&folded.as_str())
}

/// The depth of a symbolic link at `link_path` below its boundary: the number of directories
/// between the boundary and the link, so `a/b/x` has depth 2 and a link directly at the boundary
/// has depth 0.
pub fn link_depth(link_path: &RelativePath) -> usize {
    let parent = link_path.parent_path();
    if parent.is_empty() {
        0
    } else {
        parent.as_str().matches('/').count() + 1
    }
}

/// Whether `path` is the repository's root ignore file, `.loreignore` or `.urcignore` in any
/// case: a symbolic link node at that path is invalid whatever its text.
pub fn is_root_ignore_file_path(path: &RelativePath) -> bool {
    let (parent, name) = path.split_lowercase();
    parent.is_empty() && (name == DOT_LOREIGNORE || name == DOT_URCIGNORE)
}

/// The stored text for the target `raw` that the link at `link` holds on disk, read without
/// following it. Relative text is taken as written, with `\` as a separator on Windows; absolute
/// text is accepted only where it names a path below the instance `root` — matched against both
/// the root's registered path and its fully resolved final path — and becomes relative text.
pub fn stored_text_from_raw(root: &Path, link: &Path, raw: &Path) -> std::io::Result<String> {
    let raw_text = raw.to_str().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid link target")
    })?;
    if !raw.is_absolute() {
        #[cfg(windows)]
        let text = raw_text.replace('\\', "/");
        #[cfg(not(windows))]
        let text = raw_text.to_owned();
        return Ok(text);
    }
    let _ = link;
    let mut roots = vec![root.to_path_buf()];
    if let Ok(resolved) = std::fs::canonicalize(root)
        && !roots.iter().any(|held| held == &resolved)
    {
        roots.push(resolved);
    }
    for candidate in &roots {
        if let Ok(rest) = raw.strip_prefix(candidate) {
            let mut parts = Vec::new();
            for component in rest.components() {
                match component {
                    std::path::Component::Normal(name) => {
                        let Some(name) = name.to_str() else {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "invalid link target",
                            ));
                        };
                        parts.push(name);
                    }
                    std::path::Component::CurDir => {}
                    _ => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "symbolic link leaves the repository",
                        ));
                    }
                }
            }
            let text = parts.join("/");
            return Ok(if text.is_empty() {
                ".".to_owned()
            } else {
                text
            });
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "symbolic link leaves the repository",
    ))
}

/// Validates `text` as the stored target of the link at `link` below `root`, purely lexically:
/// no entry on disk is read or followed. The link's depth is counted from its lexical parent
/// below `root`.
pub fn validate_stored_text(root: &Path, link: &Path, text: &str) -> std::io::Result<()> {
    let depth = link
        .parent()
        .and_then(|parent| parent.strip_prefix(root).ok())
        .map_or(0, |relative| {
            if relative.as_os_str().is_empty() {
                0
            } else {
                relative.as_os_str().to_string_lossy().matches('/').count() + 1
            }
        });
    validate_link_text(text, depth).map_err(|error| {
        std::io::Error::new(std::io::ErrorKind::PermissionDenied, error.to_string())
    })
}

/// What resolving a symbolic link's text against a tree found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkResolution {
    /// The text resolves to a file node.
    File,
    /// The text resolves to a directory node.
    Directory,
    /// The text is valid but names no node, needs more than [`MAX_SYMLINK_HOPS`] hops, or passes
    /// through a link that is invalid or broken.
    Broken,
    /// The text breaks a rule at the link's depth.
    Invalid,
}

/// Resolves `text` from the directory `link_path` sits in against `state`'s tree, following each
/// symbolic link node it meets under its own boundary, up to [`MAX_SYMLINK_HOPS`] hops. The text
/// is validated first, so the walk never climbs past the link's boundary. Each link node is
/// resolved at most once per call.
pub async fn resolve_in_tree(
    state: &Arc<State>,
    repository: Arc<RepositoryContext>,
    link_path: &RelativePath,
    text: &str,
) -> Result<LinkResolution, crate::state::StateError> {
    use std::collections::HashSet;
    if validate_link_text(text, link_depth(link_path)).is_err()
        || is_root_ignore_file_path(link_path)
    {
        return Ok(LinkResolution::Invalid);
    }
    let mut visited: HashSet<String> = HashSet::new();
    let mut current = link_path.parent_path();
    let mut components: Vec<String> = text.split('/').map(str::to_owned).collect();
    let mut hops = 0usize;
    'walk: loop {
        // Apply the leading `..` lexically; validation already proved they stay at or above the
        // boundary, so popping never fails.
        while components
            .first()
            .is_some_and(|component| component == "..")
        {
            current.pop_name();
            components.remove(0);
        }
        let Some(name) = components.first().cloned() else {
            return Ok(LinkResolution::Directory);
        };
        let child = current.join(&name);
        let found = match state.locate_node(repository.clone(), child.as_str()).await {
            Ok(found) => found,
            Err(error) if error.is_node_not_found() => return Ok(LinkResolution::Broken),
            Err(error) => return Err(error),
        };
        let Some(node_id) = found.own_node() else {
            return Ok(LinkResolution::Broken);
        };
        let node = state.node(repository.clone(), node_id).await?;
        let last = components.len() == 1;
        if node.mode & crate::node::NodeFileMode::SYMBOLIC_LINK == 0 {
            if last {
                return Ok(if node.is_directory() {
                    LinkResolution::Directory
                } else {
                    LinkResolution::File
                });
            }
            components.remove(0);
            current = child;
            continue 'walk;
        }
        // A symbolic link node: resolve its own text from its own directory.
        if !visited.insert(child.as_str().to_lowercase()) || hops >= MAX_SYMLINK_HOPS {
            return Ok(LinkResolution::Broken);
        }
        hops += 1;
        let target_bytes = crate::immutable::read(
            repository.clone(),
            node.address,
            Some(0..MAX_SYMLINK_TEXT_BYTES + 1),
            crate::immutable::read_options_from_repository(&repository),
        )
        .await
        .map_err(|error| {
            crate::state::StateError::internal(format!("reading a symbolic link's text: {error}"))
        })?;
        let Ok(target) = std::str::from_utf8(&target_bytes) else {
            return Ok(LinkResolution::Broken);
        };
        if target.len() > MAX_SYMLINK_TEXT_BYTES
            || validate_link_text(target, link_depth(&child)).is_err()
        {
            return Ok(LinkResolution::Broken);
        }
        components.remove(0);
        current = child.parent_path();
        let mut next: Vec<String> = target.split('/').map(str::to_owned).collect();
        next.append(&mut components);
        components = next;
    }
}

/// Respells `text` in the tree's own spelling at commit time: each name that resolves in
/// `state`'s tree is stored the way the tree spells it, including the names of symbolic links it
/// passes through; the leading `..` and any names after the first one that resolves to nothing
/// stay as written.
pub async fn respell_in_tree(
    state: &Arc<State>,
    repository: Arc<RepositoryContext>,
    link_path: &RelativePath,
    text: &str,
) -> Result<String, crate::state::StateError> {
    let mut out: Vec<String> = Vec::new();
    let mut current = link_path.parent_path();
    let mut rest: Vec<&str> = text.split('/').collect();
    while let Some(&component) = rest.first() {
        if component == ".." {
            out.push("..".to_owned());
            rest.remove(0);
            let mut parent = current.clone();
            parent.pop_name();
            current = parent;
            continue;
        }
        let child = current.join(component);
        match state.locate_node(repository.clone(), child.as_str()).await {
            Ok(found) => {
                let Some(node_id) = found.own_node() else {
                    out.push(component.to_owned());
                    rest.remove(0);
                    continue;
                };
                let spelled = state.node_name_clone(repository.clone(), node_id).await?;
                current = current.join(&spelled);
                out.push(spelled);
                rest.remove(0);
            }
            Err(error) if error.is_node_not_found() => {
                // The first name that resolves to nothing, and every name after it, stays as
                // written.
                out.extend(rest.iter().map(|component| component.to_string()));
                rest.clear();
            }
            Err(error) => return Err(error),
        }
    }
    Ok(if out.is_empty() {
        ".".to_owned()
    } else {
        out.join("/")
    })
}

/// The format tag, with its version, that a sentinel file's first line opens with: Lore wrote a
/// small regular file at a symbolic link node's path instead of the link itself.
pub const SENTINEL_TAG: &str = "lore-symbolic-link";

/// Why Lore wrote a sentinel where a symbolic link node sits, instead of the link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SentinelReason {
    /// The node's text is invalid at its depth, or the node sits at the root ignore file's path.
    Invalid,
    /// The text is valid but names no node, needs more than [`MAX_SYMLINK_HOPS`] hops, passes
    /// through a link that is invalid or broken, or was obliterated.
    Broken,
    /// The text can't be resolved in this session: offline, or without access to a linked
    /// repository.
    Unresolved,
    /// The file system or the process can't hold a symbolic link.
    Unsupported,
}

impl SentinelReason {
    /// The reason's word on a sentinel's first line.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Invalid => "invalid",
            Self::Broken => "broken",
            Self::Unresolved => "unresolved",
            Self::Unsupported => "unsupported",
        }
    }

    /// The line a sentinel carries to explain the reason to a person.
    fn explanation(self) -> &'static str {
        match self {
            Self::Invalid => "Lore did not create this symbolic link: its target text is invalid.",
            Self::Broken => {
                "Lore did not create this symbolic link: its target is not in the tree."
            }
            Self::Unresolved => {
                "Lore did not create this symbolic link: it cannot be resolved in this session."
            }
            Self::Unsupported => {
                "Lore did not create this symbolic link: this file system or process cannot hold one."
            }
        }
    }
}

/// The second line of a sentinel for a symbolic link node: the node's text when Lore holds it,
/// it fits in [`MAX_SYMLINK_TEXT_BYTES`] bytes and holds no control character, and otherwise the
/// content address of the text.
pub fn sentinel_second_line(text: Option<&str>, address: &crate::lore::Address) -> String {
    match text {
        Some(text)
            if text.len() <= MAX_SYMLINK_TEXT_BYTES
                && !text.bytes().any(|byte| byte <= 0x1F || byte == 0x7F) =>
        {
            text.to_owned()
        }
        _ => address.to_string(),
    }
}

/// The whole content of the sentinel file written for `reason`: the tag and version with the
/// reason on the first line, the node's text or its address on the second, and the explanation
/// after.
pub fn sentinel_content(reason: SentinelReason, second_line: &str) -> String {
    format!(
        "{SENTINEL_TAG}/1 {}\n{second_line}\n{}\n",
        reason.as_str(),
        reason.explanation()
    )
}

/// Whether `content` is a sentinel that matches the symbolic link node whose text is `text`
/// (`None` where the stored text is not UTF-8) and whose address is `address`: the tag on the
/// first line at any version, and the node's text or the address of its text on the second. A
/// sentinel at any other path, or one that doesn't match its node, is an ordinary file.
pub fn sentinel_matches(content: &str, text: Option<&str>, address: &crate::lore::Address) -> bool {
    let mut lines = content.lines();
    let Some(first) = lines.next() else {
        return false;
    };
    let Some(tag) = first.split(' ').next() else {
        return false;
    };
    let Some(version) = tag.strip_prefix(SENTINEL_TAG) else {
        return false;
    };
    if !version.starts_with('/')
        || version[1..].is_empty()
        || !version[1..].bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let Some(second) = lines.next() else {
        return false;
    };
    text.is_some_and(|text| second == text) || second == address.to_string()
}
