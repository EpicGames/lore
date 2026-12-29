// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::borrow::Cow;
use std::fmt::Display;
use std::hash::Hash;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use lore_error_set::prelude::*;

use crate::errors::InvalidPath;
use crate::repository::is_reserved_node_name;

#[error_set]
pub enum PathError {
    InvalidPath,
}

/// Each directory above `path` and `path` itself, outermost first, with whether it is `path`,
/// `path` being a path of components separated by `/`.
pub(crate) fn covering_paths(path: &str) -> impl Iterator<Item = (&str, bool)> {
    path.match_indices('/')
        .map(|(end, _)| (&path[..end], false))
        .chain(std::iter::once((path, true)))
}

/// Whether `text` opens with a drive designator, a character and a colon, which Windows reads as
/// a drive, absolute or relative to that drive's current directory.
pub fn starts_with_drive(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some() && chars.next() == Some(':')
}

/// Whether a filesystem on some platform resolves `name` to somewhere other than an entry of its
/// own: across a separator; at a NUL, where a C string ends, as `a\0b` names `a`; to a drive,
/// where it opens with a character and a colon; or, on Windows, to another entry, where it ends in
/// a dot or a space, which Windows drops, or in a colon, or names a `$` stream type, as `a.` and
/// `a::$DATA` name the file `a` and `...` the directory holding it.
///
/// Any other colon opens a named stream of a file beside it on NTFS, or a name NTFS refuses.
pub fn resolves_elsewhere(name: &str) -> bool {
    let mut scan = NameScan::default();
    name.bytes().any(|byte| scan.refuses(byte)) || refuses_ends(name)
}

/// Whether `path`, joined below a directory, reaches anywhere but an entry below it on some
/// platform: from a root, or through a component no node may be named, one that
/// [`resolves_elsewhere`] or that is the repository's own directory.
fn leaves_its_root(path: &str) -> bool {
    if path.starts_with('/') {
        return true;
    }
    let mut start = 0;
    let mut scan = NameScan::default();
    for (index, byte) in path.bytes().chain(*b"/").enumerate() {
        if byte == b'/' {
            let component = &path[start..index];
            if refuses_ends(component) || is_reserved_node_name(component) {
                return true;
            }
            scan = NameScan::default();
            start = index + 1;
        } else if scan.refuses(byte) {
            return true;
        }
    }
    false
}

/// Whether the ends of `name` make it resolve elsewhere: a drive at its start, or a dot, a space
/// or a colon at its end.
fn refuses_ends(name: &str) -> bool {
    starts_with_drive(name) || matches!(name.as_bytes().last(), Some(b'.' | b' ' | b':'))
}

/// One pass over a name's bytes, answering [`resolves_elsewhere`] for what lies between its ends.
#[derive(Default)]
struct NameScan {
    after_colon: bool,
}

impl NameScan {
    /// Takes the name's next byte, and answers whether that byte makes the name resolve
    /// elsewhere: a separator, a NUL, or a `$` after a colon.
    fn refuses(&mut self, byte: u8) -> bool {
        let refused = matches!(byte, b'/' | b'\\' | 0) || (self.after_colon && byte == b'$');
        self.after_colon = byte == b':';
        refused
    }
}

/// Resolves `path` against the working directory of the call in progress, or
/// against this process's own when the call did not name one.
///
/// A call arriving over IPC carries the directory of the process that made it,
/// because the service's own is unrelated to the caller's.
pub fn make_absolute(path: impl AsRef<str>) -> Result<PathBuf, PathError> {
    let context = crate::runtime::try_execution_context();
    let base = context
        .as_ref()
        .and_then(|context| context.globals().working_directory())
        .map(Path::new);
    make_absolute_from(path, base)
}

/// [`make_absolute`] with the base directory supplied by the caller, for the
/// call wrappers that resolve paths before the execution context exists and so
/// cannot look it up.
///
/// This is the one sanctioned `current_dir` fallback the `disallowed_methods`
/// fence points every other caller at, so it cannot itself route through
/// [`make_absolute`]. Reached only when the caller named no base and the call
/// carries no working directory — in-process use, never a service call, which
/// fills the field on the caller's side before it crosses the IPC boundary.
#[allow(clippy::disallowed_methods)]
pub fn make_absolute_from(
    path: impl AsRef<str>,
    base: Option<&Path>,
) -> Result<PathBuf, PathError> {
    let path = path.as_ref();
    let cleanpath = clean(path.to_owned());
    // `PathBuf: FromStr` has `Err = Infallible`, so the old error arm here was
    // unreachable. Construct it directly rather than mapping an error that
    // cannot occur.
    let pathbuf = PathBuf::from(cleanpath.as_str());
    if pathbuf.is_absolute() {
        return Ok(pathbuf);
    }
    match base {
        Some(base) => Ok(base.join(pathbuf)),
        None => Ok(std::env::current_dir()
            .internal("getting the current working directory")?
            .join(pathbuf)),
    }
}

/// Returns `true` when `candidate` resolves to a location inside
/// `repository_path`, `false` only when it is confidently outside.
///
/// Asks the geometry alone, so a path through the dot directory is inside even though
/// [`RelativePath::new_from_user_path`] refuses it: callers use this to pick between read- and
/// write-dispatching, and over-classifying as inside keeps the safe (write) default. Internal
/// errors (e.g. failed `current_dir` resolution) are treated as "inside" for the same reason.
pub fn is_path_inside_repository(repository_path: &Path, candidate: &str) -> bool {
    !matches!(
        RelativePathBuf::relative_to_root(repository_path, candidate),
        Err(PathError::InvalidPath(_)),
    )
}

/// Where the working tree holds `candidate`, and `None` where it holds it nowhere: outside the
/// root, or through a dot directory at any depth, which holds a repository's own state rather
/// than content the tree tracks.
///
/// The dot directory is matched in every spelling [`is_reserved_node_name`] answers for, such as
/// `.LORE` on a filesystem that folds case. A path that cannot be resolved is held nowhere either. A caller dispatching on this reaches such
/// a path directly, which asks nothing of the repository.
pub fn repository_relative_path(repository_path: &Path, candidate: &str) -> Option<RelativePath> {
    RelativePath::new_from_user_path(repository_path, candidate).ok()
}

/// Number of path components in a repository-relative path.
#[lore_macro::test_pub]
pub(crate) fn path_depth(path: &str) -> usize {
    path.matches('/').count() + 1
}

/// Number of leading components `left` and `right` share.
#[lore_macro::test_pub]
pub(crate) fn shared_component_depth(left: &str, right: &str) -> usize {
    left.split('/')
        .zip(right.split('/'))
        .take_while(|(left, right)| left == right)
        .count()
}

/// `paths` in byte order, the order [`covers_any`] and [`overlaps_any`] search.
pub(crate) fn sorted_paths<'a>(paths: impl Iterator<Item = &'a RelativePath>) -> Vec<&'a str> {
    let mut sorted: Vec<&str> = paths.map(RelativePath::as_str).collect();
    sorted.sort_unstable();
    sorted
}

/// Whether `sorted` holds `path` or a path below it. `sorted` must be in byte order
/// ([`sorted_paths`]); the answer takes a binary search for `path` and one for the paths below it.
#[lore_macro::test_pub]
pub(crate) fn covers_any(sorted: &[&str], path: &str) -> bool {
    if sorted.binary_search(&path).is_ok() {
        return true;
    }
    // The paths below `path` follow `path/` in byte order, ahead of every other path. A sibling
    // such as `path-x` sorts between `path` and `path/`.
    let below = sorted.partition_point(|candidate| {
        candidate
            .bytes()
            .lt(path.bytes().chain(std::iter::once(b'/')))
    });
    sorted.get(below).is_some_and(|candidate| {
        candidate.as_bytes().get(path.len()) == Some(&b'/') && candidate.starts_with(path)
    })
}

/// Whether a path of `sorted` covers `path`, as [`RelativePath::covers`] answers it: the two are
/// equal, or the path of `sorted` is a path-ancestor of `path`. `sorted` must be in byte order
/// ([`sorted_paths`]); the answer takes one binary search for `path` and one for each of its
/// ancestors, where a scan compares every path.
#[lore_macro::test_pub]
pub(crate) fn covered_by_any(sorted: &[&str], path: &str) -> bool {
    sorted.binary_search(&path).is_ok()
        || path
            .match_indices('/')
            .any(|(at, _)| sorted.binary_search(&&path[..at]).is_ok())
}

/// Whether a path of `sorted` overlaps `path`, as [`RelativePath::overlaps`] answers it: the two
/// are equal, one is a path-ancestor of the other, or one is empty. `sorted` must be in byte order
/// ([`sorted_paths`]); the answer takes the searches of [`covers_any`] and one binary search for
/// each ancestor of `path`, where a scan compares every path.
#[lore_macro::test_pub]
pub(crate) fn overlaps_any(sorted: &[&str], path: &str) -> bool {
    let Some(first) = sorted.first() else {
        return false;
    };
    // The empty path sorts first.
    first.is_empty()
        || path.is_empty()
        || covers_any(sorted, path)
        || path
            .match_indices('/')
            .any(|(at, _)| sorted.binary_search(&&path[..at]).is_ok())
}

/// A repository-relative path carrying its own depth.
///
/// Ordering is by depth and then by path, which the field order gives the
/// derive. Carrying the depth counts the components once per path rather than
/// once per comparison, and leaves a sorted set grouped into depth levels.
///
/// The fields are private so the depth is always the one the path has.
#[lore_macro::test_pub]
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DepthPath {
    depth: usize,
    path: String,
}

impl DepthPath {
    #[lore_macro::test_pub]
    pub(crate) fn new(path: String) -> Self {
        Self {
            depth: path_depth(&path),
            path,
        }
    }

    #[lore_macro::test_pub]
    pub(crate) fn depth(&self) -> usize {
        self.depth
    }

    #[lore_macro::test_pub]
    pub(crate) fn path(&self) -> &str {
        &self.path
    }
}

/// A Windows verbatim path prefix, which names what follows it.
const VERBATIM_PREFIX: &str = r"\\?\";

/// A Windows device path prefix, which names what follows it.
const DEVICE_PREFIX: &str = r"\\.\";

/// Replace every `from` in `path` with `to`, leaving a path that holds no `from`
/// as it is.
///
/// [`str::replace`] has nowhere to hand back the string it was given, so it
/// allocates and copies the whole of it whether or not it replaced anything.
fn replace_present(path: &mut String, from: &str, to: &str) {
    if path.contains(from) {
        *path = path.replace(from, to);
    }
}

/// Remove the leading `prefix`, however many times `path` repeats it.
fn trim_leading(path: &mut String, prefix: &str) {
    let trimmed = path.trim_start_matches(prefix).len();
    path.drain(..(path.len() - trimmed));
}

/// xxh3 digest of a path that is already folded to lowercase.
///
/// [`crate::hash::hash_string`] folds its input before hashing it. A path that
/// carries its lowercase form does not need that second pass, and the digest is
/// the same one -- both fold by the rule in [`make_lowercase`].
pub fn lowercase_hash(lowercase: &str) -> u64 {
    crate::hash::hash_string_bytes(lowercase.as_bytes())
}

/// Fold `path` to lowercase in place where ASCII covers it, and through
/// [`str::to_lowercase`] where it does not.
fn make_lowercase(path: &mut String) {
    if path.is_ascii() {
        path.make_ascii_lowercase();
    } else {
        *path = path.to_lowercase();
    }
}

/// Collapse every run of `/` in `path` to one, in place.
///
/// [`str::replace`] takes the matches of one pass and they do not overlap, so it
/// leaves a run of three separators as a run of two.
fn collapse_separators(path: &mut String) {
    if !path.contains("//") {
        return;
    }

    let mut preceded_by_separator = false;
    path.retain(|character| {
        let repeated = preceded_by_separator && character == '/';
        preceded_by_separator = character == '/';
        !repeated
    });
}

/// Remove every `/./` from `path`.
///
/// Removing one leaves what stood either side of it adjacent, which can form
/// another, so this is taken to a fixed point where [`replace_present`] takes a
/// single pass.
fn remove_dot_segments(path: &mut String) {
    while path.contains("/./") {
        *path = path.replace("/./", "/");
    }
}

/// Resolve every `..` in `path` against the component above it.
///
/// A component is a step up only where it is `..` entire, so `...` and `..name`
/// are names like any other. One with nothing above it to resolve against is
/// kept, since a path can start below where it is rooted, except at the root of
/// an absolute path, where nothing stands above it to step up to.
fn reduce_parent_segments(path: &mut String) {
    if !path.contains("..") {
        return;
    }

    let mut remain: Vec<&str> = Vec::with_capacity(path_depth(path));
    for element in path.split('/') {
        if element.is_empty() {
            continue;
        }
        if element == ".." && !remain.is_empty() {
            #[cfg(target_family = "windows")]
            if remain.len() == 1
                && let Some(first) = remain.last()
                && first.len() == 2
                && first.chars().nth(1).unwrap_or_default() == ':'
            {
                // The drive names where the path is rooted, not a component of it.
                continue;
            }
            if let Some(last) = remain.last()
                && *last == ".."
            {
                // A step up does not resolve against a step up.
                remain.push(element);
                continue;
            }

            remain.pop();
            continue;
        }
        remain.push(element);
    }

    let mut reduced = remain.join("/");
    if path.starts_with('/') {
        trim_leading(&mut reduced, "../");
        reduced.insert(0, '/');
    }

    *path = reduced;
}

/// Checks if the path contains any ".." segments. For example "..", "subdir/.." matches.
/// A legitimate file name starting with dots does not match, e.g. "..hidden.txt"
fn contains_directory_step_up(path: &str) -> bool {
    path.contains("..") && path.split('/').any(|component| component == "..")
}

/// `path` in the form the repository names paths in: forward separators, none of
/// them repeated, and no `.` or `..` left to resolve.
pub fn clean(mut path: String) -> String {
    clean_in_place(&mut path);
    path
}

/// [`clean`] applied to a buffer the caller owns, for a loop that would
/// otherwise allocate a `String` per path it normalizes.
pub fn clean_in_place(path: &mut String) {
    replace_present(path, VERBATIM_PREFIX, "");
    replace_present(path, DEVICE_PREFIX, "");
    replace_present(path, "\\", "/");
    collapse_separators(path);
    remove_dot_segments(path);

    if path.starts_with("./") {
        trim_leading(path, "./");
    }

    if path.ends_with("/.") {
        path.truncate(path.trim_end_matches("/.").len());
    }

    reduce_parent_segments(path);
}

/// What is left of `path` below the components of `prefix_lower`, or `None`
/// where they do not name its ancestors.
///
/// Matches one component at a time against the lowercase form. A fold can change
/// the length of a component, which leaves a byte offset taken from one form of
/// a path no longer naming the same place in the other, and a prefix that stops
/// part way through a component names a sibling rather than an ancestor.
fn strip_lowercase_prefix<'a>(path: &'a str, prefix_lower: &str) -> Option<&'a str> {
    let mut remainder = path.trim_start_matches('/');
    let mut folded = String::new();

    for expected in prefix_lower.split('/').filter(|part| !part.is_empty()) {
        let (component, rest) = remainder.split_once('/').unwrap_or((remainder, ""));
        folded.clear();
        push_lowercase(&mut folded, component);
        if folded != expected {
            return None;
        }
        remainder = rest;
    }

    Some(remainder)
}

/// `path` in cleaned absolute form, resolved against the working directory if it
/// is not already absolute.
///
/// Each step takes the buffer it is handed rather than formatting a second one,
/// so a path the platform holds outside UTF-8 is an [`InvalidPath`] rather than a
/// lossy rendering of one.
fn absolute_clean(path: &Path) -> Result<String, PathError> {
    let Some(text) = path.to_str() else {
        return Err(InvalidPath {
            path: path.to_string_lossy().into_owned(),
        }
        .into());
    };

    if path.is_absolute() {
        return Ok(clean(text.to_owned()));
    }

    let absolute = make_absolute(text)?.into_os_string();
    let absolute = absolute.into_string().map_err(|absolute| InvalidPath {
        path: absolute.to_string_lossy().into_owned(),
    })?;
    Ok(clean(absolute))
}

// ============================================================================
// Shared helper functions for RelativePath and RelativePathBuf
// These operate on &str to avoid code duplication between the two types.
// ============================================================================

/// Append `name` to `out` in lowercase.
///
/// ASCII, which is the whole of nearly every path, folds into the destination's
/// spare capacity in one branchless pass and needs no string of its own, and the
/// high bits that pass accumulates say afterwards whether the fold was the usable
/// one. Testing per byte instead would stop the pass vectorizing.
///
/// Anything else takes [`str::to_lowercase`], the fold node names are hashed
/// over. Folding character by character instead would disagree with it wherever
/// the mapping depends on where in a word the character falls.
#[lore_macro::test_pub]
pub(crate) fn push_lowercase(out: &mut String, name: &str) {
    let restore = out.len();

    let was_ascii = {
        // SAFETY: the loop writes `name` back byte for byte with only `A-Z`
        // moved to `a-z`, and UTF-8 spends those encodings on nothing but those
        // scalars, so what is appended is valid UTF-8 whether or not the fold
        // turns out to be the usable one. `restore` is where a string ended, so
        // the truncate below lands on a character boundary.
        let bytes = unsafe { out.as_mut_vec() };
        bytes.reserve(name.len());

        let mut high_bits = 0u8;
        for (target, &source) in bytes.spare_capacity_mut().iter_mut().zip(name.as_bytes()) {
            high_bits |= source;
            target.write(source.to_ascii_lowercase());
        }

        // SAFETY: the reserve above left room for `name`, so the loop wrote
        // every one of its bytes.
        unsafe { bytes.set_len(restore + name.len()) };

        high_bits & 0x80 == 0
    };

    if !was_ascii {
        out.truncate(restore);
        out.push_str(&name.to_lowercase());
    }
}

/// Returns the last path component (after the last `/`).
fn name_impl(path: &str) -> &str {
    if !path.is_empty() {
        if let Some(sep) = path.rfind('/') {
            &path[(sep + 1)..]
        } else {
            path
        }
    } else {
        ""
    }
}

/// Returns the first path component (before the first `/`).
fn root_impl(path: &str) -> &str {
    if let Some(sep) = path.find('/') {
        &path[..sep]
    } else {
        path
    }
}

/// Returns everything except the last component, or None if the path has no parent.
fn parent_impl(path: &str) -> Option<&str> {
    if !path.is_empty()
        && let Some(sep) = path.rfind('/')
    {
        return Some(&path[..sep]);
    }
    None
}

/// Checks if two paths overlap (one is a prefix of or equal to the other).
fn overlaps_impl(lhs: &str, rhs: &str) -> bool {
    if lhs.is_empty() || rhs.is_empty() {
        return true;
    }

    let shortest = std::cmp::min(lhs.len(), rhs.len());

    lhs.is_char_boundary(shortest)
        && rhs.is_char_boundary(shortest)
        && lhs[..shortest] == rhs[..shortest]
        && ((lhs.len() > shortest && lhs.as_bytes()[shortest] == b'/')
            || (rhs.len() > shortest && rhs.as_bytes()[shortest] == b'/')
            || (lhs.len() == rhs.len()))
}

/// Shared data wrapped in Arc for cheap cloning
pub struct RelativePathData {
    path: String,
    path_lower: String,
}

/// The COW path type with offset-based views
///
/// A walk holds a path for every change it finds, millions for a large tree, so the size of a
/// path is a large share of what a change costs. 32-bit offsets keep it to 24 bytes.
#[derive(Clone)]
pub struct RelativePath {
    data: Arc<RelativePathData>,
    start: u32,       // View start offset into path
    end: u32,         // View end offset into path
    start_lower: u32, // View start offset into path_lower
    end_lower: u32,   // View end offset into path_lower
}

/// An offset into a path's data. Paths are bounded far below 4 GiB by every filesystem.
fn offset(value: usize) -> u32 {
    u32::try_from(value).expect("a path shorter than 4 GiB")
}

/// The shared data an empty path views, so naming one costs an atomic rather than an
/// allocation. A walk reaches for an empty path per entry the other side does not hold.
static EMPTY_PATH_DATA: std::sync::LazyLock<Arc<RelativePathData>> =
    std::sync::LazyLock::new(|| {
        Arc::new(RelativePathData {
            path: String::new(),
            path_lower: String::new(),
        })
    });

impl RelativePath {
    pub fn new() -> Self {
        RelativePath {
            data: EMPTY_PATH_DATA.clone(),
            start: 0,
            end: 0,
            start_lower: 0,
            end_lower: 0,
        }
    }

    pub fn pop(&mut self) -> &mut Self {
        if !self.is_empty() {
            if let Some(sep) = self.as_str().rfind('/') {
                // Adjust end to remove the last component
                self.end = self.start + offset(sep);

                // Adjust end_lower similarly
                if let Some(sep_lower) = self.as_lowercase_str().rfind('/') {
                    self.end_lower = self.start_lower + offset(sep_lower);
                }
            } else {
                // No separator found, clear the view
                self.end = self.start;
                self.end_lower = self.start_lower;
            }
        }
        self
    }

    pub fn pop_root(&mut self) -> &str {
        let start = self.start as usize;
        let view = &self.data.path[start..self.end as usize];
        let root_len = view.find('/').unwrap_or(view.len());
        let root = &self.data.path[start..start + root_len];

        if root_len + 1 < self.len() {
            self.start = self.start + offset(root_len) + 1;

            let view_lower =
                &self.data.path_lower[self.start_lower as usize..self.end_lower as usize];
            if let Some(sep) = view_lower.find('/') {
                self.start_lower = self.start_lower + offset(sep) + 1;
            }
        } else {
            self.start = self.end;
            self.start_lower = self.end_lower;
        }
        root
    }

    /// [`pop_root`](Self::pop_root) `count` times over, leaving a view of what
    /// is below the first `count` components. Stops at the end of the path.
    ///
    /// The data is shared, so a suffix of a path costs no allocation.
    pub fn pop_root_repeat(&mut self, count: usize) -> &mut Self {
        for _ in 0..count {
            if self.is_empty() {
                break;
            }
            self.pop_root();
        }
        self
    }

    /// Narrow the view to what stands above the last component, leaving nothing where the
    /// path holds only one.
    ///
    /// The counterpart of [`pop_root`](Self::pop_root), and like it the data is shared and
    /// only the view moves, so this costs no allocation. Both views are searched for their
    /// own separator: a path folds character for character except where a general mapping
    /// widens it, so the two offsets need not agree.
    pub fn pop_name(&mut self) {
        let separator = self.as_str().rfind('/');
        let separator_lower = self.as_lowercase_str().rfind('/');
        if let (Some(separator), Some(separator_lower)) = (separator, separator_lower) {
            self.end = self.start + offset(separator);
            self.end_lower = self.start_lower + offset(separator_lower);
        } else {
            self.end = self.start;
            self.end_lower = self.start_lower;
        }
    }

    /// The view of the leading components that end `len` bytes into the path and `len_lower`
    /// bytes into its lowercase form. The data is shared, so this costs no allocation.
    fn leading(&self, len: usize, len_lower: usize) -> Self {
        Self {
            data: self.data.clone(),
            start: self.start,
            end: self.start + offset(len),
            start_lower: self.start_lower,
            end_lower: self.start_lower + offset(len_lower),
        }
    }

    /// What stands above the last component, which is the empty path where the path holds
    /// only one. See [`pop_name`](Self::pop_name).
    pub fn parent_path(&self) -> Self {
        let mut parent = self.clone();
        parent.pop_name();
        parent
    }

    pub fn name(&self) -> &str {
        name_impl(self.as_str())
    }

    pub fn name_lowercase(&self) -> &str {
        name_impl(self.as_lowercase_str())
    }

    pub fn root(&self) -> &str {
        root_impl(self.as_str())
    }

    pub fn parent(&self) -> Option<&str> {
        parent_impl(self.as_str())
    }

    /// The lowercase form split at the last separator: everything above the last
    /// component, and the component itself. The first half is empty when the path
    /// names a single component.
    ///
    /// One scan for both halves, where [`parent`](Self::parent) and
    /// [`name_lowercase`](Self::name_lowercase) would each take their own.
    pub fn split_lowercase(&self) -> (&str, &str) {
        let lowercase = self.as_lowercase_str();
        lowercase.rsplit_once('/').unwrap_or(("", lowercase))
    }

    pub fn len(&self) -> usize {
        (self.end - self.start) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.start >= self.end
    }

    pub fn as_str(&self) -> &str {
        &self.data.path[self.start as usize..self.end as usize]
    }

    pub fn as_lowercase_str(&self) -> &str {
        &self.data.path_lower[self.start_lower as usize..self.end_lower as usize]
    }

    /// `spelled`, a spelling of this path that differs from it in case alone, as a path. Takes this
    /// path's lowercase form rather than folding `spelled` again.
    pub(crate) fn respelled(&self, spelled: String) -> RelativePath {
        debug_assert!(
            spelled
                .parse::<RelativePath>()
                .is_ok_and(|path| path.as_lowercase_str() == self.as_lowercase_str()),
            "{spelled} differs from {self} in more than case"
        );
        RelativePathBuf {
            path: spelled,
            path_lower: self.as_lowercase_str().to_owned(),
        }
        .freeze()
    }

    pub fn new_from_initial_path(name: impl AsRef<str>) -> Result<RelativePath, PathError> {
        RelativePathBuf::new_from_initial_path(name).map(|p| p.freeze())
    }

    /// Construct a path from two parts. Parts are required to be clean.
    pub fn new_from_clean_parts(root: &str, tail: &str) -> RelativePath {
        RelativePathBuf::new_from_clean_parts(root, tail).freeze()
    }

    pub fn new_from_user_path(
        repository_path: &Path,
        user_path: &str,
    ) -> Result<RelativePath, PathError> {
        RelativePathBuf::new_from_user_path(repository_path, user_path).map(|p| p.freeze())
    }

    /// [`Self::new_from_user_path`] by geometry alone, for a path a mounted filesystem hands in.
    ///
    /// A mount asks the tree whether it holds the path, and the resolver answers a path through
    /// the repository's own directory with no node, as it always has. A refusal here would reach
    /// callbacks that have no answer for one and fall back to the root instead.
    pub fn new_from_mount_path(
        repository_path: &Path,
        mount_path: &str,
    ) -> Result<RelativePath, PathError> {
        RelativePathBuf::relative_to_root(repository_path, mount_path).map(|p| p.freeze())
    }

    /// Where the path is below `repository_path`.
    ///
    /// Refuses a path that reaches anywhere else on some platform, whatever names a tree let in:
    /// one that starts at a root, and one through a component no node may be named, such as a
    /// step up, a drive or the repository's own directory.
    pub fn to_absolute_path(
        &self,
        repository_path: impl AsRef<Path>,
    ) -> Result<PathBuf, PathError> {
        let path = self.as_str();
        if leaves_its_root(path) {
            return Err(InvalidPath {
                path: path.to_owned(),
            }
            .into());
        }
        Ok(repository_path.as_ref().join(path))
    }

    /// [`Self::to_absolute_path`] written into `buffer`, whose allocation it reuses, for a caller
    /// placing many paths below one directory.
    pub fn place_below(
        &self,
        repository_path: &Path,
        buffer: &mut PathBuf,
    ) -> Result<(), PathError> {
        let path = self.as_str();
        if leaves_its_root(path) {
            return Err(InvalidPath {
                path: path.to_owned(),
            }
            .into());
        }
        buffer.as_mut_os_string().clear();
        buffer.push(repository_path);
        buffer.push(path);
        Ok(())
    }

    /// [`Self::to_absolute_path`], held in `cache` and placed there only where `cache` holds
    /// none, so a walk that never asks for it allocates nothing.
    pub fn to_absolute_path_cached<'a>(
        &self,
        repository_path: &Path,
        cache: &'a mut Option<PathBuf>,
    ) -> Result<&'a mut PathBuf, PathError> {
        match cache {
            Some(path) => Ok(path),
            None => Ok(cache.insert(self.to_absolute_path(repository_path)?)),
        }
    }

    pub fn join(&self, suffix: impl AsRef<str>) -> RelativePath {
        self.push_into_buf(suffix).freeze()
    }

    /// Convert to mutable `RelativePathBuf`.
    /// Extracts the visible portion from the Arc-wrapped data.
    /// Optimized: if this is the only reference to the data AND viewing the full string,
    /// we can take ownership instead of cloning.
    pub fn into_buf(self) -> RelativePathBuf {
        match Arc::try_unwrap(self.data) {
            Ok(data) => {
                // We have exclusive ownership
                // If we're viewing the full string, we can avoid allocation
                if self.start == 0
                    && self.end as usize == data.path.len()
                    && self.start_lower == 0
                    && self.end_lower as usize == data.path_lower.len()
                {
                    // Full view - take ownership directly
                    RelativePathBuf {
                        path: data.path,
                        path_lower: data.path_lower,
                    }
                } else {
                    // Partial view - must extract substring
                    let path = data.path[self.start as usize..self.end as usize].to_owned();
                    let path_lower = data.path_lower
                        [self.start_lower as usize..self.end_lower as usize]
                        .to_owned();
                    RelativePathBuf { path, path_lower }
                }
            }
            Err(arc) => {
                // Shared - must clone the view
                let path = arc.path[self.start as usize..self.end as usize].to_owned();
                let path_lower =
                    arc.path_lower[self.start_lower as usize..self.end_lower as usize].to_owned();
                RelativePathBuf { path, path_lower }
            }
        }
    }

    /// Room a buffer keeps beyond the path it holds, so appending a name does not grow it.
    ///
    /// Long enough for the names a tree holds in practice. A longer one costs the growth it
    /// would have cost anyway.
    pub(crate) const COMPONENT_ROOM: usize = 64;

    /// This path in a buffer holding `room` bytes beyond it, for a caller that will push and
    /// pop names onto the buffer rather than read it.
    ///
    /// Sized so the first name pushed grows neither string: an exact-sized buffer reallocates
    /// both, which for a walk holding one buffer per directory is two allocations a directory.
    /// Both views are copied rather than the lowercase one refolded, which the path already
    /// carries.
    pub fn to_buf_with_capacity(&self, room: usize) -> RelativePathBuf {
        let view = self.as_str();
        let view_lower = self.as_lowercase_str();
        let mut buffer =
            RelativePathBuf::with_capacity(view.len().max(view_lower.len()) + 1 + room);
        buffer.path.push_str(view);
        buffer.path_lower.push_str(view_lower);
        buffer
    }

    /// Efficiently append a suffix to this path, returning a new `RelativePathBuf`.
    /// This concatenates the suffix directly without adding a path separator.
    ///
    /// More efficient than `into_buf().append()` because it pre-allocates the exact
    /// capacity needed and copies directly without intermediate allocations.
    pub fn append_into_buf(&self, suffix: &str) -> RelativePathBuf {
        let view = self.as_str();
        let view_lower = self.as_lowercase_str();

        if suffix.is_empty() {
            let mut path = String::with_capacity(view.len());
            path.push_str(view);
            let mut path_lower = String::with_capacity(view_lower.len());
            path_lower.push_str(view_lower);
            return RelativePathBuf { path, path_lower };
        }

        let mut path = String::with_capacity(view.len() + suffix.len());
        path.push_str(view);
        path.push_str(suffix);

        let mut path_lower = String::with_capacity(view_lower.len() + suffix.len());
        path_lower.push_str(view_lower);
        push_lowercase(&mut path_lower, suffix);

        RelativePathBuf { path, path_lower }
    }

    /// Efficiently push a path component to this path, returning a new `RelativePathBuf`.
    /// This adds a path separator before the suffix (if the path is non-empty).
    ///
    /// More efficient than `into_buf().push()` because it pre-allocates the exact
    /// capacity needed and copies directly without intermediate allocations.
    pub fn push_into_buf(&self, suffix: impl AsRef<str>) -> RelativePathBuf {
        let view = self.as_str();
        let view_lower = self.as_lowercase_str();

        let suffix = suffix.as_ref();
        if suffix.is_empty() {
            let mut path = String::with_capacity(view.len());
            path.push_str(view);
            let mut path_lower = String::with_capacity(view_lower.len());
            path_lower.push_str(view_lower);
            return RelativePathBuf { path, path_lower };
        }

        let needs_sep = !view.is_empty();
        let sep_len = if needs_sep { 1 } else { 0 };

        let mut path = String::with_capacity(view.len() + sep_len + suffix.len());
        path.push_str(view);
        if needs_sep {
            path.push('/');
        }
        path.push_str(suffix);

        let mut path_lower = String::with_capacity(view_lower.len() + sep_len + suffix.len());
        path_lower.push_str(view_lower);
        if needs_sep {
            path_lower.push('/');
        }
        push_lowercase(&mut path_lower, suffix);

        RelativePathBuf { path, path_lower }
    }

    pub fn overlaps(&self, other: &impl AsRef<str>) -> bool {
        overlaps_impl(self.as_str(), other.as_ref())
    }

    /// Returns `true` if `self` equals `child` or is a path-ancestor of it.
    pub fn covers(&self, child: &impl AsRef<str>) -> bool {
        covers_impl(self.as_str(), child.as_ref())
    }

    /// Whether an entry of `antichain`, ordered as [`Self::dedup_to_supersets`] leaves it, covers
    /// `self` ([`Self::covers_ignore_case`]); one search, as only the entry ordered last at or
    /// before `self` can cover it.
    pub fn covered_in(&self, antichain: &[RelativePath]) -> bool {
        let at = antichain.partition_point(|entry| {
            compare_subtree_order(entry.as_lowercase_str(), self.as_lowercase_str())
                != std::cmp::Ordering::Greater
        });
        at > 0 && antichain[at - 1].covers_ignore_case(self)
    }

    /// [`covers`](Self::covers) on the lowercased form. Node lookup hashes
    /// names case-insensitively, so a path the caller resolved a node from can
    /// differ in case from the stored paths it has to be compared against.
    pub fn covers_ignore_case(&self, child: &RelativePath) -> bool {
        covers_impl(self.as_lowercase_str(), child.as_lowercase_str())
    }

    /// Returns `true` if `self` is strictly below `ancestor`, on the lowercased forms as
    /// [`covers_ignore_case`](Self::covers_ignore_case) compares them. Unlike
    /// [`below`](Self::below), `ancestor` itself is not below it, and an empty `ancestor` has
    /// nothing below it.
    pub fn is_below_ignore_case(&self, ancestor: &RelativePath) -> bool {
        let (ancestor, path) = (ancestor.as_lowercase_str(), self.as_lowercase_str());
        ancestor.len() < path.len() && covers_impl(ancestor, path)
    }

    /// The names of this path below `ancestor`, or `None` where `ancestor` does not cover it.
    ///
    /// Both are spelled from the same root, so this is what a walk rooted at `ancestor` would have
    /// accumulated to reach here. An empty `ancestor` is that root and answers for every path;
    /// `ancestor` itself yields the empty string. Names are compared as spelled, so one differing
    /// in case is not below it.
    pub fn below(&self, ancestor: &RelativePath) -> Option<&str> {
        if ancestor.is_empty() {
            return Some(self.as_str());
        }
        covers_impl(ancestor.as_str(), self.as_str())
            .then(|| self.as_str()[ancestor.len()..].trim_start_matches('/'))
    }

    /// [`below`](Self::below) comparing names case-insensitively, as node lookup does, and
    /// answering the names as this path spells them.
    pub fn below_ignore_case(&self, ancestor: &RelativePath) -> Option<&str> {
        strip_lowercase_prefix(self.as_str(), ancestor.as_lowercase_str())
    }

    /// [`overlaps`](Self::overlaps) on the lowercased form, for the same reason
    /// as [`covers_ignore_case`](Self::covers_ignore_case).
    pub fn overlaps_ignore_case(&self, other: &RelativePath) -> bool {
        overlaps_impl(self.as_lowercase_str(), other.as_lowercase_str())
    }

    /// Keeps the first of the entries of `entries` whose paths, which `path` reads, are one path
    /// in any letter case, in their order. Sorts the entries' indices: one allocation for them
    /// and one for a mark of each entry.
    pub(crate) fn keep_first_of_each<T>(entries: &mut Vec<T>, path: impl Fn(&T) -> &RelativePath) {
        let mut order: Vec<usize> = (0..entries.len()).collect();
        order.sort_unstable_by(|&a, &b| {
            path(&entries[a])
                .as_lowercase_str()
                .cmp(path(&entries[b]).as_lowercase_str())
                .then(a.cmp(&b))
        });
        let mut kept = vec![true; entries.len()];
        for pair in order.windows(2) {
            if path(&entries[pair[0]]).as_lowercase_str()
                == path(&entries[pair[1]]).as_lowercase_str()
            {
                kept[pair[1]] = false;
            }
        }
        let mut index = 0;
        entries.retain(|_| {
            index += 1;
            kept[index - 1]
        });
    }

    /// Reduces a set of paths to the minimal covering set by removing exact
    /// duplicates and replacing any descendant path with its ancestor — so each
    /// returned path is a superset of the input paths it covers.
    ///
    /// If any input path is the repository root (empty path), returns an empty
    /// `Vec` — the root covers everything, and callers should treat the empty
    /// result as "no path filter / scan the entire repository".
    ///
    /// One parent cannot hold two entries whose names differ only in case, so
    /// paths that differ only in the case of a shared component are brought onto
    /// one variation and collapse together.
    ///
    /// Comparison is structural on the canonical `/`-separated form. The
    /// returned paths are in lexicographic order.
    ///
    /// Runs in O(n log n): the sort dominates, and the scan that follows tests
    /// each path against one candidate rather than against everything kept so
    /// far. That matters at the sizes a `--targets` file reaches — a
    /// scan-against-all pass over 900,000 paths is ~4×10¹¹ comparisons, each one
    /// chasing a separate allocation, which does not finish in an hour.
    pub fn dedup_to_supersets(paths: Vec<RelativePath>) -> Vec<RelativePath> {
        Self::dedup_to_supersets_noting(paths, |_, _| {})
    }

    /// [`Self::dedup_to_supersets`], which hands `respelled` each directory it brings onto
    /// another spelling: the directory as the returned paths spell it, and as a path given spelled
    /// it instead, both views of paths given, which cost no allocation. A caller that unifies the
    /// working tree takes from them the spellings the returned paths no longer carry. A spelling
    /// is handed over once per path given that used it, and nothing is where the paths agree.
    pub fn dedup_to_supersets_noting(
        paths: Vec<RelativePath>,
        mut respelled: impl FnMut(RelativePath, RelativePath),
    ) -> Vec<RelativePath> {
        if paths.iter().any(|p| p.is_empty()) {
            return Vec::new();
        }

        // Ordered by the lowercase form, so the case variations of one entry sort
        // together and the first of them is the one the rest are brought onto.
        let mut sorted = paths;
        sorted.sort_unstable_by(|a, b| {
            compare_subtree_order(a.as_lowercase_str(), b.as_lowercase_str())
                .then_with(|| compare_subtree_order(a.as_str(), b.as_str()))
        });

        // Testing only the last kept path is sufficient, not a bug: a covering
        // path's subtree is contiguous in this order, so anything kept earlier
        // that covered this path would also cover the last kept one, and a
        // covered path is never kept. Unification runs before that test, so the
        // kept path already carries the case every later path is brought onto.
        let mut result: Vec<RelativePath> = Vec::with_capacity(sorted.len());
        for path in sorted {
            let path = match result.last() {
                Some(kept) => unify_case_with(kept, &path, &mut respelled).unwrap_or(path),
                None => path,
            };
            if !result
                .last()
                .is_some_and(|kept| covers_impl(kept.as_str(), path.as_str()))
            {
                result.push(path);
            }
        }

        // Subtree order is not the lexicographic order this returns.
        result.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
        result
    }
}

/// Byte length of the first `count` components of `path`.
fn component_prefix_len(path: &str, count: usize) -> usize {
    path.split('/')
        .take(count)
        .map(|name| name.len() + 1)
        .sum::<usize>()
        .saturating_sub(1)
}

/// `path` with the components it shares with `established` taking that path's
/// case, or `None` when the two already agree.
///
/// Components are shared as far as their lowercase forms run together: below the
/// first component the two genuinely disagree on they are in different
/// directories and neither says anything about the other.
///
/// `respelled` is handed each shared directory the two spell apart: a view of `established`
/// down to it, and a view of `path` down to it.
fn unify_case_with(
    established: &RelativePath,
    path: &RelativePath,
    mut respelled: impl FnMut(RelativePath, RelativePath),
) -> Option<RelativePath> {
    let mut established_names = established.as_str().split('/');
    let mut established_lower = established.as_lowercase_str().split('/');
    let mut path_lower = path.as_lowercase_str().split('/');

    let mut shared = 0;
    let mut differs = false;
    let (mut established_end, mut path_end, mut lower_end) = (0, 0, 0);
    for name in path.as_str().split('/') {
        let (Some(established_name), Some(established_name_lower), Some(name_lower)) = (
            established_names.next(),
            established_lower.next(),
            path_lower.next(),
        ) else {
            break;
        };
        if established_name_lower != name_lower {
            break;
        }
        let separator = usize::from(shared > 0);
        established_end += established_name.len() + separator;
        path_end += name.len() + separator;
        lower_end += name_lower.len() + separator;
        if established_name != name {
            differs = true;
            respelled(
                established.leading(established_end, lower_end),
                path.leading(path_end, lower_end),
            );
        }
        shared += 1;
    }
    if !differs {
        return None;
    }

    let established = established.as_str();
    let head = &established[..component_prefix_len(established, shared)];
    let tail = &path.as_str()[component_prefix_len(path.as_str(), shared)..];
    Some(RelativePath::new_from_clean_parts(head, tail))
}

/// Orders paths so that every path is immediately followed by its own subtree.
///
/// A byte comparison does not do that. `/` is 0x2F, so any name character below
/// it interleaves: `a/b` < `a/b.c` < `a/b/c` puts an unrelated sibling between a
/// directory and its child. Ranking the separator below every other byte makes a
/// directory's subtree the contiguous run directly after it, because `/` is then
/// the smallest thing that can follow the directory's name.
///
/// The order is total — lexicographic over the ranked bytes, then by length — so
/// it is a valid sort comparator.
fn compare_subtree_order(left: &str, right: &str) -> std::cmp::Ordering {
    fn rank(byte: u8) -> u16 {
        if byte == b'/' { 0 } else { byte as u16 + 1 }
    }

    let (left, right) = (left.as_bytes(), right.as_bytes());
    for (a, b) in left.iter().zip(right.iter()) {
        if a != b {
            return rank(*a).cmp(&rank(*b));
        }
    }
    left.len().cmp(&right.len())
}

/// Returns `true` if `parent` equals `child`, or is a strict path-ancestor of
/// `child` (i.e. `child` starts with `parent` followed by a `/`).
fn covers_impl(parent: &str, child: &str) -> bool {
    if parent.len() == child.len() {
        return parent == child;
    }
    if parent.len() < child.len() {
        return child.as_bytes()[parent.len()] == b'/' && child.starts_with(parent);
    }
    false
}

/// Iterator that yields deduplicated ancestor paths for staging.
/// See [`expand_path_ancestors`] for details.
pub struct ExpandPathAncestors {
    /// Paths sorted alphabetically, processed from the end (reverse order)
    sorted_paths: Vec<RelativePath>,
    /// Index from the end of `sorted_paths` (0 = last element)
    path_index_from_end: usize,
    /// Remaining components of current path (uses `pop_root` to walk through)
    remaining: RelativePath,
    /// Partial path being built up component by component
    partial: RelativePathBuf,
    /// Last path yielded, used to skip already-covered prefixes
    last_yielded: RelativePathBuf,
}

impl ExpandPathAncestors {
    fn new(mut paths: Vec<RelativePath>) -> Self {
        paths.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        Self {
            sorted_paths: paths,
            path_index_from_end: 0,
            remaining: RelativePath::new(),
            partial: RelativePathBuf::new(),
            last_yielded: RelativePathBuf::new(),
        }
    }
}

impl Iterator for ExpandPathAncestors {
    type Item = RelativePath;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            // If remaining is empty, move to the next path
            if self.remaining.is_empty() {
                if self.path_index_from_end >= self.sorted_paths.len() {
                    return None;
                }
                let path_idx = self.sorted_paths.len() - 1 - self.path_index_from_end;
                self.remaining = self.sorted_paths[path_idx].clone();
                self.partial.clear();
                self.path_index_from_end += 1;
            }

            // Pop the next component and build partial path
            let component = self.remaining.pop_root();
            self.partial.push(component);

            // Skip if partial is a prefix of last_yielded (already covered)
            if self.last_yielded.overlaps(&self.partial)
                && self.partial.len() <= self.last_yielded.len()
            {
                continue;
            }

            self.last_yielded = self.partial.clone();
            return Some(self.partial.clone().freeze());
        }
    }
}

/// Given a list of paths, compute the deduplicated set of ancestor paths that need to be
/// created/staged. This processes paths to avoid returning the same path component twice.
///
/// Returns an iterator that yields paths lazily.
///
/// For example, given `["a/b/c", "a/b/d"]`, this yields `["a", "a/b", "a/b/d", "a/b/c"]`
/// because after processing "a/b/d", the shared prefix "a/b" is already covered,
/// so only the full path "a/b/c" remains to be yielded.
pub fn expand_path_ancestors(paths: Vec<RelativePath>) -> ExpandPathAncestors {
    ExpandPathAncestors::new(paths)
}

impl std::fmt::Debug for RelativePath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Display for RelativePath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RelativePath {
    type Err = std::convert::Infallible;

    fn from_str(path: &str) -> Result<Self, std::convert::Infallible> {
        let mut path_lower = String::with_capacity(path.len());
        push_lowercase(&mut path_lower, path);
        let end = offset(path.len());
        let end_lower = offset(path_lower.len());
        Ok(RelativePath {
            data: Arc::new(RelativePathData {
                path: path.to_owned(),
                path_lower,
            }),
            start: 0,
            end,
            start_lower: 0,
            end_lower,
        })
    }
}

impl PartialEq for RelativePath {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for RelativePath {}

impl Hash for RelativePath {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl AsRef<str> for RelativePath {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Default for RelativePath {
    fn default() -> Self {
        Self::new()
    }
}

/// Owned, mutable version of `RelativePath`.
/// This type stores owned `String` fields and supports mutation operations.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RelativePathBuf {
    path: String,
    path_lower: String,
}

impl Default for RelativePathBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl RelativePathBuf {
    /// Create a new empty `RelativePathBuf`.
    ///
    /// Reserves room for a path of typical depth, for the buffers that are
    /// built up a component at a time. A path whose length is known at
    /// construction takes [`RelativePathBuf::with_capacity`] instead.
    pub fn new() -> Self {
        RelativePathBuf::with_capacity(256)
    }

    /// An empty `RelativePathBuf` with room for `capacity` bytes in each of the
    /// two strings it keeps.
    ///
    /// Both are reserves rather than limits: a path lowercases character for
    /// character except where a general mapping widens it, and that grows.
    pub fn with_capacity(capacity: usize) -> Self {
        RelativePathBuf {
            path: String::with_capacity(capacity),
            path_lower: String::with_capacity(capacity),
        }
    }

    /// Construct from an initial path string.
    /// Validates that the path is not absolute, holds no step up, and cleans it.
    ///
    /// Only a path carrying a separator it does not keep is rewritten. Trimming
    /// and the canonical separator are what nearly every path already holds, and
    /// establishing that costs no string of its own.
    pub fn new_from_initial_path(name: impl AsRef<str>) -> Result<RelativePathBuf, PathError> {
        let name = name.as_ref().trim_matches('/');
        if starts_with_drive(name) {
            return Err(InvalidPath {
                path: name.to_string(),
            }
            .into());
        }
        let name = if name.contains('\\') || name.contains("//") {
            let mut rewritten = name.replace('\\', "/");
            collapse_separators(&mut rewritten);
            Cow::Owned(rewritten)
        } else {
            Cow::Borrowed(name)
        };
        let name = name.trim_start_matches("./");
        if contains_directory_step_up(name) {
            return Err(InvalidPath {
                path: name.to_string(),
            }
            .into());
        }
        let mut initial_path = RelativePathBuf::with_capacity(name.len());
        if name != "." && !name.is_empty() {
            initial_path.push(name);
        }
        Ok(initial_path)
    }

    /// Construct a path from two clean parts (root and tail).
    /// Parts are required to be clean.
    pub fn new_from_clean_parts(mut root: &str, mut tail: &str) -> RelativePathBuf {
        if root.ends_with('/') {
            root = &root[..(root.len() - 1)];
        }
        if tail.starts_with('/') {
            tail = &tail[1..tail.len()];
        }
        let mut path = RelativePathBuf::with_capacity(root.len() + tail.len() + 1);
        if !root.is_empty() {
            path.push(root);
        }
        if !tail.is_empty() {
            path.push(tail);
        }
        path
    }

    /// Construct from a user-provided path relative to a repository path.
    /// Makes the user path absolute if needed, then computes the relative portion.
    ///
    /// A path through the repository's own directory, in any spelling and at any depth, or
    /// through a name a filesystem resolves elsewhere, such as a drive, is an invalid path: no
    /// node carries such a name, so the tree holds nothing there, and a lookup by it would
    /// otherwise reach a node a revision holds under that name.
    pub fn new_from_user_path(
        repository_path: &Path,
        user_path: &str,
    ) -> Result<RelativePathBuf, PathError> {
        let path = Self::relative_to_root(repository_path, user_path)?;
        if path
            .path
            .split('/')
            .any(|name| is_reserved_node_name(name) || resolves_elsewhere(name))
        {
            return Err(InvalidPath { path: path.path }.into());
        }
        Ok(path)
    }

    /// The portion of `user_path` below `repository_path`, by geometry alone: what
    /// [`Self::new_from_user_path`] answers before asking whether the tree can hold the path.
    fn relative_to_root(
        repository_path: &Path,
        user_path: &str,
    ) -> Result<RelativePathBuf, PathError> {
        if user_path == "." || user_path.is_empty() {
            return Ok(RelativePathBuf::with_capacity(0));
        }

        let absolute_path = absolute_clean(Path::new(user_path))?;

        let mut repository_path = absolute_clean(repository_path)?;
        make_lowercase(&mut repository_path);

        let Some(relative_path) = strip_lowercase_prefix(&absolute_path, &repository_path) else {
            return Err(InvalidPath {
                path: absolute_path,
            }
            .into());
        };

        let relative_path = relative_path.trim_matches('/');
        if relative_path.is_empty() || relative_path == "." {
            return Ok(RelativePathBuf::with_capacity(0));
        }

        let mut out_path = RelativePathBuf::with_capacity(relative_path.len());
        out_path.push(relative_path);
        Ok(out_path)
    }

    /// Append a path component, adding separator if needed.
    /// Updates `path_lower` to maintain lowercase invariant.
    ///
    /// Reserves the separator where it adds one and the name's length in each string.
    pub fn push(&mut self, name: impl AsRef<str>) -> &mut Self {
        let name = name.as_ref();
        if name.is_empty() {
            return self;
        }

        let separator = !self.path.is_empty() && !self.path.ends_with('/');
        self.path.reserve(usize::from(separator) + name.len());
        if separator {
            self.path.push('/');
        }
        self.path.push_str(name);

        self.path_lower.reserve(usize::from(separator) + name.len());
        if separator {
            self.path_lower.push('/');
        }
        push_lowercase(&mut self.path_lower, name);

        self
    }

    /// Room for `additional` more bytes in each of the two strings, so a push that short does not
    /// grow them.
    pub fn reserve(&mut self, additional: usize) {
        self.path.reserve(additional);
        self.path_lower.reserve(additional);
    }

    /// Holds `path`, copying both of its views into the strings this buffer already has, so a
    /// buffer reused for path after path grows only for a longer one.
    pub fn assign(&mut self, path: &RelativePath) {
        self.path.clear();
        self.path.push_str(path.as_str());
        self.path_lower.clear();
        self.path_lower.push_str(path.as_lowercase_str());
    }

    /// Reset both `path` and `path_lower` to empty.
    pub fn clear(&mut self) {
        self.path.clear();
        self.path_lower.clear();
    }

    /// Concatenate raw string to `path`, updating `path_lower`.
    pub fn append(&mut self, suffix: &str) -> &mut Self {
        if suffix.is_empty() {
            return self;
        }

        self.path.push_str(suffix);
        push_lowercase(&mut self.path_lower, suffix);

        self
    }

    /// Append a path component and return self (consuming variant of push).
    pub fn join(mut self, suffix: &str) -> Self {
        self.push(suffix);
        self
    }

    /// Returns a reference to the path string.
    pub fn as_str(&self) -> &str {
        &self.path
    }

    /// Returns a reference to the lowercase path string.
    pub fn as_lowercase_str(&self) -> &str {
        &self.path_lower
    }

    /// Returns the last path component (after the last `/`).
    pub fn name(&self) -> &str {
        name_impl(self.as_str())
    }

    /// Returns the lowercase version of the last path component.
    pub fn name_lowercase(&self) -> &str {
        name_impl(self.as_lowercase_str())
    }

    /// Returns the first path component (before the first `/`).
    pub fn root(&self) -> &str {
        root_impl(self.as_str())
    }

    /// Returns everything except the last component, or None if the path has no parent.
    pub fn parent(&self) -> Option<&str> {
        parent_impl(self.as_str())
    }

    /// The lowercase form split at the last separator: everything above the last
    /// component, and the component itself. The first half is empty when the path
    /// names a single component.
    ///
    /// One scan for both halves, where [`parent`](Self::parent) and
    /// [`name_lowercase`](Self::name_lowercase) would each take their own.
    pub fn split_lowercase(&self) -> (&str, &str) {
        let lowercase = self.as_lowercase_str();
        lowercase.rsplit_once('/').unwrap_or(("", lowercase))
    }

    /// Returns the length of the path string.
    pub fn len(&self) -> usize {
        self.path.len()
    }

    /// Returns true if the path is empty.
    pub fn is_empty(&self) -> bool {
        self.path.is_empty()
    }

    /// Checks if this path overlaps with another (one is a prefix of or equal to the other).
    pub fn overlaps(&self, other: &impl AsRef<str>) -> bool {
        overlaps_impl(self.as_str(), other.as_ref())
    }

    /// Remove the last path component (everything after the last `/`).
    pub fn pop(&mut self) -> &mut Self {
        if !self.is_empty() {
            if let Some(sep) = self.path.rfind('/') {
                self.path.truncate(sep);
                if let Some(sep) = self.path_lower.rfind('/') {
                    self.path_lower.truncate(sep);
                }
            } else {
                self.path.clear();
                self.path_lower.clear();
            }
        }
        self
    }

    /// Helper method: push a component and then freeze to `RelativePath`.
    /// This is a convenience method to avoid the issue of `push()` returning &mut Self.
    pub fn push_and_freeze(mut self, name: impl AsRef<str>) -> RelativePath {
        self.push(name);
        self.freeze()
    }

    /// Helper method: append a suffix and then freeze to `RelativePath`.
    /// This is a convenience method to avoid the issue of `append()` returning &mut Self.
    pub fn append_and_freeze(mut self, suffix: &str) -> RelativePath {
        self.append(suffix);
        self.freeze()
    }

    /// Convert to immutable `RelativePath`.
    /// Creates an Arc-wrapped data structure with the full view.
    pub fn freeze(self) -> RelativePath {
        let end = offset(self.path.len());
        let end_lower = offset(self.path_lower.len());
        RelativePath {
            data: Arc::new(RelativePathData {
                path: self.path,
                path_lower: self.path_lower,
            }),
            start: 0,
            end,
            start_lower: 0,
            end_lower,
        }
    }
}

/// The child a walk is looking at, appended to the buffer its directory carries and taken
/// off again when the look is over.
///
/// A directory's entries are asked about one at a time, so one buffer answers for all of
/// them and an entry the walk reports nothing about costs no path of its own. Taking the
/// name off on drop is what leaves the buffer holding the directory's own path however the
/// walk leaves the entry.
pub struct EntryPath<'a> {
    buffer: &'a mut RelativePathBuf,
}

impl<'a> EntryPath<'a> {
    /// Append `name` to `buffer`, to be taken off again when the result is dropped.
    pub fn enter(buffer: &'a mut RelativePathBuf, name: &str) -> Self {
        buffer.push(name);
        Self { buffer }
    }

    /// The path as it stands, for asking a question about it.
    pub fn path(&self) -> &RelativePathBuf {
        self.buffer
    }

    /// A path of its own, for recording it or walking below it.
    pub fn to_path(&self) -> RelativePath {
        self.buffer.clone().freeze()
    }
}

impl Drop for EntryPath<'_> {
    fn drop(&mut self) {
        self.buffer.pop();
    }
}

impl std::fmt::Debug for RelativePathBuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.path.as_str())
    }
}

impl Display for RelativePathBuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.path.as_str())
    }
}

impl AsRef<str> for RelativePathBuf {
    fn as_ref(&self) -> &str {
        self.path.as_str()
    }
}

/// Whether a path `path_of` reads from an item of `sorted`, sorted by that path, is below
/// `directory`.
pub(crate) fn sorted_holds_below<T>(
    sorted: &[T],
    path_of: impl Fn(&T) -> &str,
    directory: &RelativePath,
) -> bool {
    let prefix = format!("{directory}/");
    let first = sorted.partition_point(|item| path_of(item) < prefix.as_str());
    sorted
        .get(first)
        .is_some_and(|item| path_of(item).starts_with(&prefix))
}
