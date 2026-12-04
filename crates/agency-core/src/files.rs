use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use std::path::{Component, Path, PathBuf};

/// Files larger than this are reported as `too_large` rather than read.
pub(crate) const MAX_FILE_BYTES: u64 = 2_000_000;

/// Cap for raw (binary) reads used by previews — images/PDFs run bigger than
/// source files, but a preview still shouldn't drag hundreds of MB over IPC.
pub(crate) const MAX_BINARY_BYTES: u64 = 25_000_000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
    /// For directories: whether they contain at least one entry, so the tree can
    /// show an expand arrow only on folders that have something to reveal. Always
    /// false for files. Best-effort: an unreadable directory reports false.
    pub has_children: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileContents {
    pub text: String,
    pub binary: bool,
    pub too_large: bool,
    /// The file as it stood when `text` was read, so an open editor can ask
    /// [`stat_file`] later whether the disk has moved on from what it holds.
    #[serde(flatten)]
    pub stat: FileStat,
}

/// A change signature for one file: what an open editor keeps to notice a
/// write it did not make. Modification time and size together, because a
/// write that keeps the size still moves the mtime, and a copy that keeps the
/// mtime (`cp -p`, a checkout) still usually changes the size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileStat {
    /// Modification time, epoch milliseconds (0 when the platform won't say).
    pub mtime_ms: i64,
    pub size: u64,
}

impl FileStat {
    fn of(meta: &std::fs::Metadata) -> Self {
        FileStat { mtime_ms: mtime_ms(meta), size: meta.len() }
    }
}

/// Modification time as epoch milliseconds, 0 when the platform won't say.
fn mtime_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Join `rel` onto `root` and return a path guaranteed to stay inside `root`.
///
/// Three layers of defense:
///  1. Lexical: reject parent-dir (`..`), absolute, and drive-prefix components.
///  2. If the target already resolves on disk, canonicalize it (following every
///     symlink) and require it to stay within the canonicalized root — so an
///     existing symlink pointing outside `root` cannot be read or overwritten.
///  3. If the target does not resolve (a new file to create, or a dangling
///     symlink), canonicalize its parent directory and require *that* to stay
///     within the root, then reject when the final component is itself a symlink.
///     Without this, `fs::write` would follow a dangling symlink and create the
///     file at its out-of-root target — a write-anywhere primitive.
pub(crate) fn resolve_within(root: &Path, rel: &str) -> Result<PathBuf> {
    let mut normalized = PathBuf::new();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(c) => normalized.push(c),
            Component::CurDir => {}
            Component::ParentDir => bail!("path escapes root: {rel}"),
            Component::RootDir | Component::Prefix(_) => bail!("absolute path not allowed: {rel}"),
        }
    }
    let candidate = root.join(normalized);

    let real_root =
        root.canonicalize().map_err(|e| anyhow!("cannot resolve root {}: {e}", root.display()))?;

    // Case 2: the candidate exists (file, dir, or non-dangling symlink). Resolve
    // it fully and require containment.
    if let Ok(resolved) = candidate.canonicalize() {
        if !resolved.starts_with(&real_root) {
            bail!("path escapes root via symlink: {rel}");
        }
        return Ok(candidate);
    }

    // Case 3: the candidate does not resolve. Its parent must exist and stay
    // within the root once symlinks are resolved...
    let parent = candidate.parent().ok_or_else(|| anyhow!("path has no parent: {rel}"))?;
    let real_parent =
        parent.canonicalize().map_err(|e| anyhow!("cannot resolve parent of {rel}: {e}"))?;
    if !real_parent.starts_with(&real_root) {
        bail!("path escapes root via symlink: {rel}");
    }
    // ...and the final component must not itself be a symlink, which `fs::write`
    // would follow out of the root (e.g. a dangling symlink pointing outside).
    // This is deliberately conservative: a symlink whose target merely doesn't
    // exist yet is rejected even if it points within root — safe over permissive,
    // and the editor never needs to write through an unresolved symlink.
    if candidate.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(false) {
        bail!("path is a symlink that does not resolve within root: {rel}");
    }
    Ok(candidate)
}

/// List a single directory level. Directories sort before files; ties broken by name.
pub fn list_dir(root: &Path, rel: &str) -> Result<Vec<DirEntry>> {
    let dir = resolve_within(root, rel)?;
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let is_dir = entry.file_type()?.is_dir();
        // Cheap emptiness probe: open the subdir and pull a single entry. Only
        // runs for directories, and only one level below what the user opened,
        // so browsing cost stays proportional to what's actually expanded.
        let has_children = is_dir && dir_has_entry(&entry.path());
        out.push(DirEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_dir,
            has_children,
        });
    }
    out.sort_by(|a, b| (!a.is_dir, &a.name).cmp(&(!b.is_dir, &b.name)));
    Ok(out)
}

/// True if `dir` contains at least one entry. Unreadable directories (permission
/// denied, races) report false rather than erroring — the arrow is a hint, not a
/// guarantee, and expansion surfaces any real error.
fn dir_has_entry(dir: &Path) -> bool {
    std::fs::read_dir(dir).map(|mut it| it.next().is_some()).unwrap_or(false)
}

/// Create an empty file at `rel`. Fails if it already exists so an accidental
/// "New File" over an existing name can't truncate it.
pub fn create_file(root: &Path, rel: &str) -> Result<()> {
    let path = resolve_within(root, rel)?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| anyhow!("cannot create {}: {e}", path.display()))?;
    Ok(())
}

/// Create a directory at `rel` (its parent must already exist). Fails if the
/// path already exists.
pub fn create_dir(root: &Path, rel: &str) -> Result<()> {
    let path = resolve_within(root, rel)?;
    std::fs::create_dir(&path).map_err(|e| anyhow!("cannot create {}: {e}", path.display()))?;
    Ok(())
}

/// Append `rel` to the root's `.gitignore` as an anchored pattern, creating the
/// file if it doesn't exist. Anchoring with a leading slash ("/src/foo") means
/// the entry ignores this exact path rather than every same-named file in the
/// tree; directories get a trailing slash. A no-op when the path is already
/// covered by a line in the file, so repeated use never piles up duplicates.
/// Returns whether a new line was written (false = already ignored).
pub fn add_to_gitignore(root: &Path, rel: &str) -> Result<bool> {
    let target = resolve_within(root, rel)?;
    // The changes panel passes an untracked folder exactly as `git status`
    // reports it, with a trailing slash: ".npm-cache/". That slash used to
    // survive into the pattern, so the entry written was "/.npm-cache//", which
    // git matches nothing with — the folder stayed in every diff until it was
    // edited by hand. Trim the ends, and let a trailing slash stand in as the
    // is-a-directory hint for a row whose folder git collapsed.
    let body = rel.trim_matches('/');
    if body.is_empty() {
        bail!("cannot ignore the worktree root");
    }
    let is_dir = target.is_dir() || rel.ends_with('/');
    let pattern = format!("/{body}{}", if is_dir { "/" } else { "" });

    let gi_path = root.join(".gitignore");
    let existing = std::fs::read_to_string(&gi_path).unwrap_or_default();
    if existing.lines().any(|l| ignore_line_covers(l, body, is_dir)) {
        return Ok(false);
    }
    let mut out = existing;
    // Ensure the previous entry is newline-terminated before appending ours.
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&pattern);
    out.push('\n');
    std::fs::write(&gi_path, out).map_err(|e| anyhow!("cannot write .gitignore: {e}"))?;
    Ok(true)
}

/// Whether an existing `.gitignore` line already ignores the path `body` (a
/// root-relative path with no slashes at either end). The forms this function
/// writes and the hand-written equivalents of them all count: "/build/",
/// "/build", "build/" and "build" every one cover the folder `build`, and a
/// line with no interior slash ("node_modules/") covers the path at any depth,
/// which is how it reads to git. A trailing slash restricts a pattern to
/// directories, so "build/" does not cover a *file* named `build`. Wildcards
/// and negations are left alone: deciding whether "*.log" already covers
/// "a.log" is git's job, and guessing wrong here means silently declining to
/// ignore what the user asked to ignore.
fn ignore_line_covers(line: &str, body: &str, is_dir: bool) -> bool {
    let line = line.trim();
    if line.starts_with('#') || line.starts_with('!') || line.contains(['*', '?', '[']) {
        return false;
    }
    let (pattern, dir_only) = match line.strip_suffix('/') {
        Some(rest) => (rest, true),
        None => (line, false),
    };
    if dir_only && !is_dir {
        return false;
    }
    match pattern.strip_prefix('/') {
        // Anchored: matches this exact path, from the root down.
        Some(anchored) => anchored == body,
        // Unanchored and single-segment: matches that name at any depth.
        None if !pattern.contains('/') => body.rsplit('/').next() == Some(pattern),
        None => pattern == body,
    }
}

/// True when the relative path `inner` is `outer` itself or sits underneath it.
/// Compared segment-wise, so "src2/x" is not inside "src".
pub(crate) fn is_within(outer: &str, inner: &str) -> bool {
    let outer = outer.trim_matches('/');
    let inner = inner.trim_matches('/');
    // The root contains everything, itself included.
    if outer.is_empty() {
        return true;
    }
    inner == outer || inner.strip_prefix(outer).is_some_and(|rest| rest.starts_with('/'))
}

/// Rename/move `from` to `to`, both resolved within `root`. Refuses to clobber an
/// existing destination.
pub fn rename_path(root: &Path, from: &str, to: &str) -> Result<()> {
    // Dragging a folder onto something inside itself. `fs::rename` reports that
    // as a bare EINVAL ("Invalid argument"), which says nothing about what the
    // user just did.
    if is_within(from, to) {
        bail!("cannot move {from} inside itself");
    }
    let src = resolve_within(root, from)?;
    let dst = resolve_within(root, to)?;
    if dst.symlink_metadata().is_ok() {
        bail!("destination already exists: {to}");
    }
    std::fs::rename(&src, &dst).map_err(|e| anyhow!("cannot rename {from}{to}: {e}"))?;
    Ok(())
}

/// Copy the file or directory at `from` to `to`, both within `root`. Refuses to
/// clobber an existing destination, and refuses to copy a folder into its own
/// subtree, where the walk would recurse into the copy it is still writing.
pub fn copy_path(root: &Path, from: &str, to: &str) -> Result<()> {
    if is_within(from, to) {
        bail!("cannot copy {from} inside itself");
    }
    let src = resolve_within(root, from)?;
    let dst = resolve_within(root, to)?;
    if dst.symlink_metadata().is_ok() {
        bail!("destination already exists: {to}");
    }
    copy_tree(&src, &dst).map_err(|e| anyhow!("cannot copy {from} → {to}: {e}"))
}

/// Recursive copy of one entry. Symlinks are recreated as links rather than
/// followed: following one copies through it to wherever it points, which for a
/// link out of the root is an escape and for a link back up the tree is an
/// unbounded loop. `resolve_within` guards the two endpoints; this guards the
/// walk between them.
fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        return copy_symlink(src, dst);
    }
    if !meta.is_dir() {
        // A named pipe, socket or device. `fs::copy` opens its source with a
        // blocking `open`, and on a FIFO with no writer that was still blocked
        // 3 s later, with the command holding the main thread: the app froze
        // for good. Nothing a user copies into a repo is one of these.
        if !meta.is_file() {
            bail!("not a regular file: {}", src.display());
        }
        std::fs::copy(src, dst)?;
        return Ok(());
    }
    std::fs::create_dir(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        copy_tree(&entry.path(), &dst.join(entry.file_name()))?;
    }
    Ok(())
}

#[cfg(unix)]
fn copy_symlink(src: &Path, dst: &Path) -> Result<()> {
    std::os::unix::fs::symlink(std::fs::read_link(src)?, dst)?;
    Ok(())
}

/// Windows needs to know whether the target is a file or a directory before it
/// can make the link, and making either usually needs privileges Agency does not
/// have. Skipping the link silently would be a copy that quietly lost part of
/// the tree, so this says what it could not do.
#[cfg(not(unix))]
fn copy_symlink(src: &Path, _dst: &Path) -> Result<()> {
    bail!("cannot copy the symlink {}", src.display())
}

/// Move the file or directory at `rel` to the OS trash (recoverable), rather than
/// deleting it permanently.
pub fn trash_path(root: &Path, rel: &str) -> Result<()> {
    let path = resolve_within(root, rel)?;
    trash::delete(&path).map_err(|e| anyhow!("cannot delete {}: {e}", path.display()))?;
    Ok(())
}

/// Resolve `rel` to an absolute path within `root` (for "reveal in Finder" /
/// "copy path"). The path is validated by `resolve_within` and must exist.
pub fn abs_path(root: &Path, rel: &str) -> Result<PathBuf> {
    let path = resolve_within(root, rel)?;
    if path.symlink_metadata().is_err() {
        bail!("path does not exist: {rel}");
    }
    Ok(path)
}

/// A path printed by a program running in a root, resolved on disk.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkedPath {
    /// Absolute, symlink-resolved path.
    pub abs_path: String,
    /// The same path relative to the root, when it lives inside it. `None` for
    /// anything outside — that opens with the OS rather than in the Files tab.
    pub rel_path: Option<String>,
    pub is_dir: bool,
}

/// Resolve a path as an agent printed it — the backing check behind clickable
/// paths in terminal output (`lib/termLinks.ts` finds the candidates).
///
/// Unlike `resolve_within`, this deliberately resolves *outside* the root too:
/// a terminal prints paths from anywhere, and `~/notes.md` or `/etc/hosts` is
/// as clickable in a bare terminal as a file in the checkout. Containment is
/// reported (`rel_path`) rather than enforced, so the caller can open what is
/// inside the root in the app and hand the rest to the OS.
///
/// Returns `None` for anything that doesn't exist, which is what keeps prose
/// that merely looks path-shaped ("e.g", "v1.2") from being underlined.
pub fn resolve_printed_path(root: &Path, text: &str, home: Option<&Path>) -> Option<LinkedPath> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let expanded = if text == "~" || text.starts_with("~/") {
        home?.join(text.trim_start_matches('~').trim_start_matches('/'))
    } else if text.starts_with('/') {
        PathBuf::from(text)
    } else {
        root.join(text)
    };
    // Canonicalizing is both the existence check and the symlink resolution, so
    // containment is judged on where the path really lands.
    let target = expanded.canonicalize().ok()?;
    let is_dir = target.is_dir();
    let rel = root
        .canonicalize()
        .ok()
        .and_then(|r| target.strip_prefix(r).ok().map(|p| p.to_string_lossy().into_owned()))
        // The root itself is inside the root, but "" is not a file the Files
        // tab can open; treat it as an outside hit and let the OS have it.
        .filter(|p| !p.is_empty());
    Some(LinkedPath { abs_path: target.to_string_lossy().into_owned(), rel_path: rel, is_dir })
}

/// Read a file's contents. Oversized files are flagged `too_large`; files
/// containing a NUL byte or any invalid UTF-8 are flagged `binary` (we only
/// return `text` for content that is genuinely valid UTF-8, so the editor never
/// silently rewrites replacement characters). In the binary/too-large cases
/// `text` is empty.
pub fn read_file(root: &Path, rel: &str) -> Result<FileContents> {
    let path = resolve_within(root, rel)?;
    let meta = std::fs::metadata(&path)?;
    // Taken before the read, never after: a write landing between the two
    // then costs one spare re-read, whereas a stat taken after it would sign
    // for text the editor never saw and that write would go unnoticed.
    let stat = FileStat::of(&meta);
    if meta.len() > MAX_FILE_BYTES {
        return Ok(FileContents { text: String::new(), binary: false, too_large: true, stat });
    }
    let bytes = std::fs::read(&path)?;
    // NUL is valid UTF-8 (U+0000) but a reliable binary signal, so check it
    // first; then require the rest to decode losslessly.
    if bytes.contains(&0u8) {
        return Ok(FileContents { text: String::new(), binary: true, too_large: false, stat });
    }
    match String::from_utf8(bytes) {
        Ok(text) => Ok(FileContents { text, binary: false, too_large: false, stat }),
        Err(_) => Ok(FileContents { text: String::new(), binary: true, too_large: false, stat }),
    }
}

/// The change signature of the file at `rel`, without reading it.
///
/// An open editor tab held whatever it read until the tab was closed and the
/// file reopened: an agent editing that same file in the worktree, the case
/// the Files view exists for, showed nothing (AGE-228). The window-focus
/// re-read of AGE-162 never fires while the user sits watching the agent
/// work, which is exactly when they want to see the edit land. So each open
/// tab asks this every couple of seconds, on the file tree's own cadence, and
/// re-reads only when the answer moves. A stat is cheap enough to ask for a
/// dozen open tabs; re-reading a dozen files every two seconds is not.
pub fn stat_file(root: &Path, rel: &str) -> Result<FileStat> {
    let path = resolve_within(root, rel)?;
    Ok(FileStat::of(&std::fs::metadata(&path)?))
}

/// Whether the file at `rel` still has a conflict marker at the start of a
/// line.
///
/// The conflict pane answers this from the text it read, but it cannot read
/// every file: a binary one, or one over [`MAX_FILE_BYTES`], arrives with no
/// text at all and its "Mark resolved" button had nothing to check. A
/// conflicted `pnpm-lock.yaml` is routinely past 2 MB, and lockfiles are among
/// the files that conflict most, so that button could stage a `UU` file with
/// `<<<<<<< HEAD` still in it — the AGE-199 failure by another route. Reading
/// a line at a time here holds no more than one line of any size of file in
/// memory, so the check is the same for a 2 KB file and a 200 MB one.
///
/// Only the two outer markers count, and only as whole markers, matching what
/// the pane's own parser treats as one: a row of seven equals signs is an RST
/// heading's underline, and calling that a conflict would refuse to stage a
/// file that was never conflicted.
pub fn has_conflict_markers(root: &Path, rel: &str) -> Result<bool> {
    use std::io::BufRead;
    let path = resolve_within(root, rel)?;
    let mut reader = std::io::BufReader::new(std::fs::File::open(&path)?);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(false);
        }
        if is_conflict_marker(&line) {
            return Ok(true);
        }
    }
}

/// One line of [`has_conflict_markers`]: seven `<` or seven `>`, then the end
/// of the line or a space. A carriage return ends the line too, for the same
/// reason the UI's parser accepts one: in a CRLF checkout every marker git
/// wrote arrives with a `\r` where this looks for the end.
fn is_conflict_marker(line: &[u8]) -> bool {
    for m in [b"<<<<<<<", b">>>>>>>"] {
        if let Some(rest) = line.strip_prefix(m.as_slice()) {
            return matches!(rest.first(), None | Some(b' ') | Some(b'\r') | Some(b'\n'));
        }
    }
    false
}

/// Write `contents` to the file at `rel` within `root`.
pub fn write_file(root: &Path, rel: &str, contents: &str) -> Result<()> {
    let path = resolve_within(root, rel)?;
    std::fs::write(&path, contents)?;
    Ok(())
}

/// Find a top-level directory whose name matches `name` case-insensitively and
/// return its actual on-disk name. An exact match wins over case variants;
/// among variants the alphabetically first is chosen so the result is stable.
pub fn find_dir_case_insensitive(root: &Path, name: &str) -> Result<Option<String>> {
    let want = name.to_ascii_lowercase();
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let actual = entry.file_name().to_string_lossy().into_owned();
        if actual.to_ascii_lowercase() == want {
            if actual == name {
                return Ok(Some(actual));
            }
            candidates.push(actual);
        }
    }
    candidates.sort();
    Ok(candidates.into_iter().next())
}

/// Write raw bytes to a new file at `rel`. Refuses to clobber an existing file
/// (the caller retries with a different name) and rejects oversized payloads.
pub fn write_file_bytes(root: &Path, rel: &str, bytes: &[u8]) -> Result<()> {
    if bytes.len() as u64 > MAX_BINARY_BYTES {
        bail!("file too large: {} bytes", bytes.len());
    }
    let path = resolve_within(root, rel)?;
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| anyhow!("cannot create {}: {e}", path.display()))?;
    f.write_all(bytes)?;
    Ok(())
}

/// Copy an outside file into `rel` under `root` — the drop/file-picker half of
/// attaching, where the UI gets a path rather than bytes and so cannot call
/// `write_file_bytes` itself.
///
/// The source is deliberately unconstrained: it is whatever the user dragged
/// out of Finder or chose in the picker, which is consent enough to read it
/// (the same consent the picker plugin already grants). Only the destination
/// is jailed — it goes through `write_file_bytes`, inheriting containment, the
/// no-clobber rule, and the size cap. `metadata` follows symlinks, so dropping
/// a Finder alias imports what it points at, which is what the user sees.
pub fn import_file(root: &Path, src: &Path, rel: &str) -> Result<()> {
    let meta = std::fs::metadata(src).map_err(|e| anyhow!("cannot read {}: {e}", src.display()))?;
    if meta.is_dir() {
        // Said plainly: this is what a user gets back for dropping a folder in.
        bail!("folders can't be added, only files");
    }
    if !meta.is_file() {
        bail!("not a file: {}", src.display());
    }
    // Checked here so an oversized file is rejected before it is read into
    // memory; write_file_bytes checks again on what actually arrived.
    if meta.len() > MAX_BINARY_BYTES {
        bail!("file too large: {} bytes", meta.len());
    }
    let bytes = std::fs::read(src).map_err(|e| anyhow!("cannot read {}: {e}", src.display()))?;
    write_file_bytes(root, rel, &bytes)
}

/// What [`import_path`] brought in, so the tree can treat a folder as a folder
/// rather than as one more attachment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Imported {
    pub folder: bool,
    /// A `.git` inside the folder was left behind. Copied, it makes the folder a
    /// repository inside the user's, which `git add` records as a gitlink with
    /// no `.gitmodules`: a submodule nobody can fetch, in the next PR. The tree
    /// says so, because the copy is then not the whole folder.
    pub left_out_git: bool,
}

/// Caps on a drop, checked before anything is written (for a folder, by a
/// stat-only walk). The bytes cap is the only one on a lone file. A drop is one careless gesture away from being a home directory,
/// and the copy would otherwise run until the disk filled, leaving the user a
/// half-copied tree in their repo.
const MAX_IMPORT_BYTES: u64 = 500_000_000;
const MAX_IMPORT_ENTRIES: usize = 20_000;

/// [`import_file`], plus folders: the Files and Docs trees' half of dropping
/// in from Finder, where a folder is as reasonable a thing to drag as a file.
/// Issue attachments stay on `import_file`, since a folder is not something a
/// note can link to.
///
/// A folder is copied whole, with the same symlink rule as [`copy_path`]
/// (links are recreated, never followed), less any `.git` (see
/// [`Imported::left_out_git`]). A file, alone or in a folder, is streamed
/// rather than read whole, so a drop answers to one cap, [`MAX_IMPORT_BYTES`],
/// and not to the 25 MB one `import_file` needs for holding a file in memory.
/// Either lands all or nothing: the destination is created fresh, and a copy
/// that fails partway is removed rather than left half there.
pub fn import_path(root: &Path, src: &Path, rel: &str) -> Result<Imported> {
    let meta = std::fs::metadata(src).map_err(|e| anyhow!("cannot read {}: {e}", src.display()))?;
    if !meta.is_dir() {
        import_one_file(root, src, rel, &meta)?;
        return Ok(Imported { folder: false, left_out_git: false });
    }
    let dst = resolve_within(root, rel)?;
    if dst.symlink_metadata().is_ok() {
        bail!("destination already exists: {rel}");
    }
    // Dropping a folder of the open repo onto one of its own subfolders: the
    // copy would walk into the tree it is still writing.
    let real_src = src.canonicalize().map_err(|e| anyhow!("cannot read {}: {e}", src.display()))?;
    let parent = dst.parent().ok_or_else(|| anyhow!("path has no parent: {rel}"))?;
    if parent.canonicalize()?.starts_with(&real_src) {
        bail!("can't add a folder inside itself");
    }
    let left_out_git = survey_import(&real_src)?;
    std::fs::create_dir(&dst).map_err(|e| anyhow!("cannot create {rel}: {e}"))?;
    if let Err(e) = copy_import_contents(&real_src, &dst) {
        // Only ever the tree this call just created: `create_dir` above fails
        // on anything that was already there.
        if let Err(cleanup) = std::fs::remove_dir_all(&dst) {
            bail!("{e}; the partial copy at {rel} could not be removed: {cleanup}");
        }
        return Err(e);
    }
    Ok(Imported { folder: true, left_out_git })
}

/// A lone dropped file, streamed in under the folder cap. `meta` is the
/// source's, links followed, as [`import_path`] read it.
fn import_one_file(root: &Path, src: &Path, rel: &str, meta: &std::fs::Metadata) -> Result<()> {
    // Checked on the followed metadata, before `open`: a named pipe would
    // block the open with no writer to end it.
    if !meta.is_file() {
        bail!("not a file: {}", src.display());
    }
    if meta.len() > MAX_IMPORT_BYTES {
        bail!("file too large: more than {} MB", MAX_IMPORT_BYTES / 1_000_000);
    }
    let dst = resolve_within(root, rel)?;
    let mut from =
        std::fs::File::open(src).map_err(|e| anyhow!("cannot read {}: {e}", src.display()))?;
    let mut to = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&dst)
        .map_err(|e| anyhow!("cannot create {rel}: {e}"))?;
    if let Err(e) = std::io::copy(&mut from, &mut to) {
        drop(to);
        // `create_new` above means this is only ever the file this call made.
        if let Err(cleanup) = std::fs::remove_file(&dst) {
            bail!(
                "cannot copy {}: {e}; the partial copy at {rel} could not be removed: {cleanup}",
                src.display()
            );
        }
        bail!("cannot copy {}: {e}", src.display());
    }
    Ok(())
}

/// Names never copied in from a dropped folder, at any depth. `.git` is a
/// folder in a clone and a file in a linked worktree or a submodule; either
/// makes git treat the copy as an embedded repository.
fn left_out_of_import(name: &std::ffi::OsStr) -> bool {
    name == ".git"
}

/// Walk `dir` as [`copy_import_contents`] will (stat only, symlinks counted and
/// never followed) and refuse it, before anything is written, if it is past a
/// cap or holds something that cannot be copied. Returns whether it held a
/// `.git` that the copy will leave out.
fn survey_import(dir: &Path) -> Result<bool> {
    let mut bytes: u64 = 0;
    let mut entries: usize = 0;
    let mut left_out_git = false;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let listing =
            std::fs::read_dir(&d).map_err(|e| anyhow!("cannot read {}: {e}", d.display()))?;
        for entry in listing {
            let entry = entry.map_err(|e| anyhow!("cannot read {}: {e}", d.display()))?;
            if left_out_of_import(&entry.file_name()) {
                left_out_git = true;
                continue;
            }
            entries += 1;
            if entries > MAX_IMPORT_ENTRIES {
                bail!("folder too large: more than {MAX_IMPORT_ENTRIES} items");
            }
            let path = entry.path();
            let meta = path
                .symlink_metadata()
                .map_err(|e| anyhow!("cannot read {}: {e}", path.display()))?;
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                bytes += meta.len();
                if bytes > MAX_IMPORT_BYTES {
                    bail!("folder too large: more than {} MB", MAX_IMPORT_BYTES / 1_000_000);
                }
            } else if !meta.file_type().is_symlink() {
                // Said here, before anything is written; `copy_tree` refuses it
                // too, for a pipe that appears between this walk and the copy.
                bail!("not a regular file: {}", path.display());
            }
        }
    }
    Ok(left_out_git)
}

/// Copy what is inside `src` into the existing folder `dst`, entry by entry
/// through [`copy_tree`], less anything [`left_out_of_import`] names. Errors
/// name the entry that failed, since a drop can hold thousands and a bare
/// "Permission denied" says nothing about which.
fn copy_import_contents(src: &Path, dst: &Path) -> Result<()> {
    let listing =
        std::fs::read_dir(src).map_err(|e| anyhow!("cannot read {}: {e}", src.display()))?;
    for entry in listing {
        let entry = entry.map_err(|e| anyhow!("cannot read {}: {e}", src.display()))?;
        let name = entry.file_name();
        if left_out_of_import(&name) {
            continue;
        }
        let (from, to) = (entry.path(), dst.join(&name));
        // `file_type` does not follow links, so a link to a folder goes to
        // `copy_tree` and is recreated rather than walked.
        let is_dir =
            entry.file_type().map_err(|e| anyhow!("cannot read {}: {e}", from.display()))?.is_dir();
        if is_dir {
            std::fs::create_dir(&to).map_err(|e| anyhow!("cannot copy {}: {e}", from.display()))?;
            copy_import_contents(&from, &to)?;
        } else {
            copy_tree(&from, &to).map_err(|e| anyhow!("cannot copy {}: {e}", from.display()))?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocFile {
    /// Path relative to the scanned directory, `/`-separated.
    pub path: String,
    pub text: String,
    pub too_large: bool,
}

/// Corpus caps: a docs folder is expected to be small; these guard against
/// pointing the scan at something pathological. Hitting a cap stops the walk
/// but still returns what was collected — the index is best-effort.
const MAX_CORPUS_FILES: usize = 2000;
const MAX_CORPUS_BYTES: u64 = 20_000_000;

/// Cap on reported folders, so a pathological tree can't flood the pane.
const MAX_CORPUS_DIRS: usize = 2000;

/// Cap on reported attachments, for the same reason as the folder cap: point
/// the docs dir at a build output tree and the pane would drown in it.
const MAX_CORPUS_ATTACHMENTS: usize = 2000;

/// One pass over the corpus: every markdown file, every folder, and the name
/// of every other file (the attachments the notes link to).
struct Walk {
    /// `(rel_path, abs_path, metadata)` per markdown file.
    files: Vec<(String, std::path::PathBuf, std::fs::Metadata)>,
    /// Rel paths of every folder the walk entered, sorted. Folders with notes
    /// under them are implied by the note paths too; the ones that are not are
    /// the whole point of this list.
    dirs: Vec<String>,
    /// Rel paths of every non-markdown file, sorted. Bodies are never read
    /// here — the tree shows them as rows and the Files viewer loads the one
    /// that gets opened.
    attachments: Vec<String>,
}

impl Walk {
    /// Both name lists go out sorted, so a poll can compare them position-wise
    /// against the last pass instead of building a set every tick.
    fn sort(&mut self) {
        self.dirs.sort();
        self.attachments.sort();
    }
}

/// Walk the docs corpus under `rel_dir` (same skip rules everywhere the corpus
/// is touched: hidden dirs, symlinks, node_modules; file-count cap). The
/// shared base for the full read, the stat-only pass, and anything else that
/// must agree with them on what "the corpus" is.
///
/// Folders are reported whatever they hold, because the alternatives both
/// confuse: keying on markdown made a folder vanish once the user filled it
/// with images (AGE-120), and keying on emptiness made it vanish once Finder
/// dropped a `.DS_Store` in it. A docs folder is expected to be notes, so the
/// skip rules (hidden, node_modules) plus MAX_CORPUS_DIRS are the only guard
/// against a tree full of build output.
///
/// Non-markdown files come back separately, because a folder of screenshots
/// reported as a folder and nothing else read as empty and was not (AGE-121).
/// Dotfiles are left out of that list: the markdown filter used to hide them
/// by accident, and `.DS_Store` as a visible row is nobody's attachment.
fn walk_corpus(root: &Path, rel_dir: &str) -> Result<Walk> {
    let base = resolve_within(root, rel_dir)?;
    let mut out = Walk { files: Vec::new(), dirs: Vec::new(), attachments: Vec::new() };
    let mut stack = vec![(base, String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        // Recorded before the read, so an unreadable folder is still a row.
        // The scanned dir itself is the tree root, never a row in it.
        if !prefix.is_empty() && out.dirs.len() < MAX_CORPUS_DIRS {
            out.dirs.push(prefix.clone());
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(it) => it,
            Err(_) => continue, // unreadable subdir: skip, don't fail the corpus
        };
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                if name.starts_with('.') || name == "node_modules" {
                    continue;
                }
                stack.push((entry.path(), rel));
                continue;
            }
            if !ft.is_file() {
                continue; // symlinks (incl. symlinked dirs) are skipped entirely
            }
            let lower = name.to_ascii_lowercase();
            if !lower.ends_with(".md") && !lower.ends_with(".markdown") {
                if !name.starts_with('.') && out.attachments.len() < MAX_CORPUS_ATTACHMENTS {
                    out.attachments.push(rel);
                }
                continue;
            }
            if out.files.len() >= MAX_CORPUS_FILES {
                out.sort();
                return Ok(out);
            }
            let Ok(meta) = entry.metadata() else { continue };
            out.files.push((rel, entry.path(), meta));
        }
    }
    out.sort();
    Ok(out)
}

/// Recursively read every markdown file under `rel_dir` in one pass, for the
/// docs index (links, tags, search). Hidden directories, symlinked directories,
/// and node_modules are skipped; per-file and total caps apply. Files that
/// aren't valid UTF-8 are skipped; oversized ones are listed with `too_large`
/// set and empty text so the tree can still show them.
pub fn read_markdown_corpus(root: &Path, rel_dir: &str) -> Result<Vec<DocFile>> {
    let mut out = Vec::new();
    let mut total: u64 = 0;
    for (rel, abs, meta) in walk_corpus(root, rel_dir)?.files {
        if total >= MAX_CORPUS_BYTES {
            return Ok(out);
        }
        if meta.len() > MAX_FILE_BYTES {
            out.push(DocFile { path: rel, text: String::new(), too_large: true });
            continue;
        }
        let Ok(bytes) = std::fs::read(&abs) else { continue };
        let Ok(text) = String::from_utf8(bytes) else { continue };
        total += text.len() as u64;
        out.push(DocFile { path: rel, text, too_large: false });
    }
    Ok(out)
}

/// One corpus file's change signature: enough for a poll to decide whether the
/// body needs re-reading, at stat cost instead of read cost.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocStat {
    /// Path relative to the scanned directory, `/`-separated.
    pub path: String,
    /// Modification time, epoch milliseconds (0 when the platform won't say).
    pub mtime_ms: i64,
    pub size: u64,
}

/// What a docs poll gets back: a change signature per markdown file, every
/// folder under the docs dir, and every attachment sitting beside the notes.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocsScan {
    pub files: Vec<DocStat>,
    /// Rel paths of every folder, sorted. The tree derives its folders from
    /// note paths, so without these a folder holding no notes has nowhere to
    /// come from and vanishes the moment the view is rebuilt.
    pub dirs: Vec<String>,
    /// Rel paths of every non-markdown file, sorted. Names only: the tree
    /// draws a row per attachment, and nothing reads a body until one is
    /// opened in the Files viewer.
    pub attachments: Vec<String>,
}

/// Stat-only pass over the docs corpus — same walk, same skips, no body reads.
/// Steady-state polls diff this against their cache and fetch bodies only for
/// markdown files that actually changed; folders and attachments are compared
/// by name alone.
pub fn scan_markdown_stats(root: &Path, rel_dir: &str) -> Result<DocsScan> {
    let walk = walk_corpus(root, rel_dir)?;
    Ok(DocsScan {
        files: walk
            .files
            .into_iter()
            .map(|(rel, _, meta)| DocStat {
                path: rel,
                mtime_ms: mtime_ms(&meta),
                size: meta.len(),
            })
            .collect(),
        dirs: walk.dirs,
        attachments: walk.attachments,
    })
}

/// Read a named subset of the markdown corpus (the poll's "these changed"
/// list). Paths resolve through the jail relative to `rel_dir`; files deleted
/// between the stat pass and this read are silently skipped — the next poll
/// reports them as removed. Same UTF-8 / too-large handling as the full read.
pub fn read_markdown_files(root: &Path, rel_dir: &str, paths: &[String]) -> Result<Vec<DocFile>> {
    let base = resolve_within(root, rel_dir)?;
    let mut out = Vec::new();
    let mut total: u64 = 0;
    for rel in paths.iter().take(MAX_CORPUS_FILES) {
        if total >= MAX_CORPUS_BYTES {
            break;
        }
        let path = resolve_within(&base, rel)?;
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        if meta.len() > MAX_FILE_BYTES {
            out.push(DocFile { path: rel.clone(), text: String::new(), too_large: true });
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let Ok(text) = String::from_utf8(bytes) else { continue };
        total += text.len() as u64;
        out.push(DocFile { path: rel.clone(), text, too_large: false });
    }
    Ok(out)
}

/// One `- [ ]` / `- [x]` checkbox found in the markdown corpus.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskHit {
    /// Path relative to the scanned directory, `/`-separated.
    pub path: String,
    /// 0-based line number of the task line.
    pub line: u32,
    pub checked: bool,
    /// The task's text with bullet and marker stripped, trimmed.
    pub text: String,
}

/// Parse `- [ ] text` / `- [x] text` (also `*`/`+` bullets, any indentation).
/// The 3-char marker must be followed by a space or end the line. Returns
/// (checked, text) or None.
fn parse_task_line(line: &str) -> Option<(bool, &str)> {
    let s = line.trim_start();
    let rest = ["- ", "* ", "+ "].iter().find_map(|p| s.strip_prefix(p))?;
    let checked = match rest.get(..3)? {
        "[ ]" => false,
        "[x]" | "[X]" => true,
        _ => return None,
    };
    let tail = &rest[3..];
    if !tail.is_empty() && !tail.starts_with(' ') {
        return None;
    }
    Some((checked, tail.trim()))
}

/// Collect every checkbox task in the markdown corpus under `rel_dir` — the
/// same walk (and therefore the same file set) as the docs index, skipping
/// fenced code blocks the way the frontend parser does. Feeds the Home Tasks
/// aggregation, so only task lines cross the IPC boundary, not corpus bodies.
pub fn scan_tasks(root: &Path, rel_dir: &str) -> Result<Vec<TaskHit>> {
    let mut out = Vec::new();
    let mut total: u64 = 0;
    for (rel, abs, meta) in walk_corpus(root, rel_dir)?.files {
        if total >= MAX_CORPUS_BYTES {
            break;
        }
        if meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&abs) else { continue };
        let Ok(text) = String::from_utf8(bytes) else { continue };
        total += text.len() as u64;
        let mut in_fence = false;
        for (i, line) in text.split('\n').enumerate() {
            if line.starts_with("```") || line.starts_with("~~~") {
                in_fence = !in_fence;
                continue;
            }
            if in_fence {
                continue;
            }
            if let Some((checked, task)) = parse_task_line(line) {
                out.push(TaskHit {
                    path: rel.clone(),
                    line: i as u32,
                    checked,
                    text: task.to_string(),
                });
            }
        }
    }
    Ok(out)
}

/// Flip the checkbox on one task line, in place. The caller's view of the file
/// may be stale (agents and editors write concurrently), so the addressed line
/// is re-verified: it must still parse as a task in the opposite state of
/// `checked`. On a mismatch nothing is written and `false` comes back — the
/// caller refreshes. The write is atomic (temp + rename) so a reader never
/// sees a torn file.
pub fn toggle_task(
    root: &Path,
    rel_dir: &str,
    rel: &str,
    line: u32,
    checked: bool,
) -> Result<bool> {
    let base = resolve_within(root, rel_dir)?;
    let path = resolve_within(&base, rel)?;
    let text = std::fs::read_to_string(&path)?;
    let lines: Vec<&str> = text.split('\n').collect();
    let Some(target) = lines.get(line as usize) else {
        return Ok(false);
    };
    let Some((was, _)) = parse_task_line(target) else {
        return Ok(false);
    };
    if was == checked {
        return Ok(false);
    }
    let marker_at = (target.len() - target.trim_start().len()) + 2;
    let mut new_line = String::with_capacity(target.len());
    new_line.push_str(&target[..marker_at]);
    new_line.push_str(if checked { "[x]" } else { "[ ]" });
    new_line.push_str(&target[marker_at + 3..]);
    let mut out: Vec<&str> = lines;
    out[line as usize] = &new_line;
    crate::issuefs::atomic_write(&path, &out.join("\n"))?;
    Ok(true)
}

#[derive(Debug, Clone)]
pub struct BinaryFile {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
    pub too_large: bool,
    /// The file as it stood when `bytes` was read, so an open image or PDF can
    /// follow a rewrite the way a text tab does (AGE-284).
    pub stat: FileStat,
}

/// MIME type by extension for the preview formats the UI knows how to render.
/// Everything else is `application/octet-stream`, which the UI treats as
/// "no preview".
pub fn mime_for(rel: &str) -> &'static str {
    let ext = Path::new(rel)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "m4a" => "audio/mp4",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "ogv" => "video/ogg",
        _ => "application/octet-stream",
    }
}

/// Read a file's raw bytes for previewing (images, PDFs). Same containment
/// rules as `read_file`; oversized files come back empty with `too_large` set.
pub fn read_file_bytes(root: &Path, rel: &str) -> Result<BinaryFile> {
    let path = resolve_within(root, rel)?;
    let mime = mime_for(rel);
    let meta = std::fs::metadata(&path)?;
    // Before the read, for the reason `read_file` gives.
    let stat = FileStat::of(&meta);
    if meta.len() > MAX_BINARY_BYTES {
        return Ok(BinaryFile { bytes: Vec::new(), mime, too_large: true, stat });
    }
    Ok(BinaryFile { bytes: std::fs::read(&path)?, mime, too_large: false, stat })
}

#[cfg(test)]
mod printed_path_tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn resolves_paths_relative_to_the_root() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}").unwrap();

        let got = resolve_printed_path(dir.path(), "src/main.rs", None).unwrap();
        assert_eq!(got.rel_path.as_deref(), Some("src/main.rs"));
        assert!(!got.is_dir);
        assert!(got.abs_path.ends_with("src/main.rs"));

        // "./" prefixed and directory forms land the same way.
        assert_eq!(
            resolve_printed_path(dir.path(), "./src/main.rs", None).unwrap().rel_path.as_deref(),
            Some("src/main.rs"),
        );
        let d = resolve_printed_path(dir.path(), "src", None).unwrap();
        assert!(d.is_dir);
        assert_eq!(d.rel_path.as_deref(), Some("src"));
    }

    #[test]
    fn absolute_paths_inside_the_root_come_back_relative() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.md"), "x").unwrap();
        let abs = dir.path().canonicalize().unwrap().join("a.md");

        let got = resolve_printed_path(dir.path(), abs.to_str().unwrap(), None).unwrap();
        assert_eq!(got.rel_path.as_deref(), Some("a.md"));
    }

    #[test]
    fn paths_outside_the_root_resolve_without_a_relative_path() {
        let dir = tempdir().unwrap();
        let other = tempdir().unwrap();
        std::fs::write(other.path().join("elsewhere.txt"), "x").unwrap();
        let abs = other.path().join("elsewhere.txt");

        let got = resolve_printed_path(dir.path(), abs.to_str().unwrap(), None).unwrap();
        assert_eq!(got.rel_path, None);
        assert!(got.abs_path.ends_with("elsewhere.txt"));
    }

    #[test]
    fn expands_a_leading_tilde_against_the_given_home() {
        let home = tempdir().unwrap();
        std::fs::write(home.path().join("notes.md"), "x").unwrap();
        let root = tempdir().unwrap();

        let got = resolve_printed_path(root.path(), "~/notes.md", Some(home.path())).unwrap();
        assert_eq!(got.rel_path, None);
        assert!(got.abs_path.ends_with("notes.md"));
        // No home to expand against is a miss, not a path named "~".
        assert_eq!(resolve_printed_path(root.path(), "~/notes.md", None), None);
    }

    #[test]
    fn what_does_not_exist_is_not_a_link() {
        let dir = tempdir().unwrap();
        assert_eq!(resolve_printed_path(dir.path(), "e.g", None), None);
        assert_eq!(resolve_printed_path(dir.path(), "src/nope.rs", None), None);
        assert_eq!(resolve_printed_path(dir.path(), "", None), None);
        // The root itself exists but is nothing to open in the Files tab.
        assert_eq!(resolve_printed_path(dir.path(), ".", None).unwrap().rel_path, None);
    }
}

#[cfg(test)]
mod transfer_tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn is_within_compares_whole_segments() {
        assert!(is_within("src", "src"));
        assert!(is_within("src", "src/a/b.rs"));
        // A name that merely starts the same is a sibling, not a child.
        assert!(!is_within("src", "src2/a.rs"));
        assert!(!is_within("src/a", "src/ab"));
        assert!(!is_within("src/a.rs", "src/b.rs"));
        // The tree root ("") holds everything.
        assert!(is_within("", "anything"));
        assert!(!is_within("a", ""));
    }

    #[test]
    fn copy_path_duplicates_a_file_and_refuses_to_clobber() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.txt"), "hello").unwrap();

        copy_path(root, "a.txt", "a 2.txt").unwrap();
        assert_eq!(std::fs::read_to_string(root.join("a 2.txt")).unwrap(), "hello");
        // The original is untouched — this is a copy, not a move.
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "hello");

        let err = copy_path(root, "a.txt", "a 2.txt").unwrap_err().to_string();
        assert!(err.contains("already exists"), "{err}");
    }

    #[test]
    fn copy_path_recurses_into_folders() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        std::fs::write(root.join("src/top.rs"), "top").unwrap();
        std::fs::write(root.join("src/deep/leaf.rs"), "leaf").unwrap();
        std::fs::create_dir(root.join("out")).unwrap();

        copy_path(root, "src", "out/src").unwrap();
        assert_eq!(std::fs::read_to_string(root.join("out/src/top.rs")).unwrap(), "top");
        assert_eq!(std::fs::read_to_string(root.join("out/src/deep/leaf.rs")).unwrap(), "leaf");
    }

    #[test]
    fn copy_path_refuses_a_folder_into_its_own_subtree() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/deep")).unwrap();

        let err = copy_path(root, "src", "src/deep/src").unwrap_err().to_string();
        assert!(err.contains("inside itself"), "{err}");
        assert!(!root.join("src/deep/src").exists());
    }

    #[cfg(unix)]
    #[test]
    fn copy_path_recreates_symlinks_instead_of_following_them() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let outside = tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "not ours").unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.txt"), root.join("src/link"))
            .unwrap();

        copy_path(root, "src", "copy").unwrap();
        let copied = root.join("copy/link");
        assert!(copied.symlink_metadata().unwrap().file_type().is_symlink());
        // The link was copied as a link; its target was never read through.
        assert_eq!(std::fs::read_link(&copied).unwrap(), outside.path().join("secret.txt"));
    }

    #[test]
    fn rename_path_refuses_a_folder_into_its_own_subtree() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/deep")).unwrap();

        let err = rename_path(root, "src", "src/deep/src").unwrap_err().to_string();
        assert!(err.contains("inside itself"), "{err}");
        assert!(root.join("src/deep").is_dir());
    }

    #[test]
    fn rename_path_still_moves_between_folders() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::create_dir(root.join("src2")).unwrap();
        std::fs::write(root.join("src/a.txt"), "x").unwrap();

        rename_path(root, "src/a.txt", "src2/a.txt").unwrap();
        assert!(!root.join("src/a.txt").exists());
        assert_eq!(std::fs::read_to_string(root.join("src2/a.txt")).unwrap(), "x");
        // And a sibling whose name is a prefix of the source is not "inside" it.
        rename_path(root, "src", "src2/src").unwrap();
        assert!(root.join("src2/src").is_dir());
    }
}

#[cfg(test)]
mod root_as_vault_tests {
    use super::*;
    use tempfile::tempdir;

    // The workspace project uses the *whole folder* as its docs vault, which
    // reaches these functions as the empty relative path. That must mean "the
    // root itself" — never an error, never an escape.

    #[test]
    fn resolve_within_empty_rel_is_the_root() {
        let dir = tempdir().unwrap();
        let got = resolve_within(dir.path(), "").unwrap();
        assert_eq!(got.canonicalize().unwrap(), dir.path().canonicalize().unwrap());
    }

    #[test]
    fn list_dir_empty_rel_lists_the_root() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.md"), "x").unwrap();
        std::fs::create_dir(dir.path().join("journal")).unwrap();
        let names: Vec<String> =
            list_dir(dir.path(), "").unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, vec!["journal", "a.md"]);
    }

    #[test]
    fn read_markdown_corpus_empty_rel_walks_the_root() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("top.md"), "# top").unwrap();
        std::fs::create_dir(dir.path().join("journal")).unwrap();
        std::fs::write(dir.path().join("journal/2026-07-28.md"), "# today").unwrap();
        // Hidden dirs are still skipped from the vault walk.
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git/skip.md"), "no").unwrap();

        let mut paths: Vec<String> =
            read_markdown_corpus(dir.path(), "").unwrap().into_iter().map(|f| f.path).collect();
        paths.sort();
        assert_eq!(paths, vec!["journal/2026-07-28.md", "top.md"]);
    }
}

#[cfg(test)]
mod corpus_stats_tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn stats_cover_the_same_files_as_the_corpus_read() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("docs/sub")).unwrap();
        std::fs::create_dir_all(root.join("docs/.hidden")).unwrap();
        std::fs::write(root.join("docs/a.md"), "# a").unwrap();
        std::fs::write(root.join("docs/sub/b.md"), "# b").unwrap();
        std::fs::write(root.join("docs/notes.txt"), "not markdown").unwrap();
        std::fs::write(root.join("docs/.hidden/c.md"), "skipped").unwrap();

        let mut stat_paths: Vec<String> =
            scan_markdown_stats(root, "docs").unwrap().files.into_iter().map(|s| s.path).collect();
        let mut corpus_paths: Vec<String> =
            read_markdown_corpus(root, "docs").unwrap().into_iter().map(|f| f.path).collect();
        stat_paths.sort();
        corpus_paths.sort();
        assert_eq!(stat_paths, corpus_paths);
        assert_eq!(stat_paths, vec!["a.md", "sub/b.md"]);

        // Signatures change when a file does.
        let before = scan_markdown_stats(root, "docs").unwrap();
        let a = before.files.iter().find(|s| s.path == "a.md").unwrap();
        assert_eq!(a.size, 3);
        assert!(a.mtime_ms > 0);
        std::fs::write(root.join("docs/a.md"), "# a grew").unwrap();
        let after = scan_markdown_stats(root, "docs").unwrap();
        assert_ne!(after.files.iter().find(|s| s.path == "a.md").unwrap().size, a.size);
    }

    #[test]
    fn scan_reports_attachments_beside_the_notes() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("docs/shots")).unwrap();
        std::fs::create_dir_all(root.join("docs/.hidden")).unwrap();
        std::fs::write(root.join("docs/a.md"), "# a").unwrap();
        std::fs::write(root.join("docs/notes.txt"), "not markdown").unwrap();
        std::fs::write(root.join("docs/shots/login.png"), [0x89, b'P']).unwrap();
        // The markdown filter used to hide these by accident; keep it that way.
        std::fs::write(root.join("docs/.DS_Store"), "junk").unwrap();
        std::fs::write(root.join("docs/.hidden/c.png"), "skipped").unwrap();

        let scan = scan_markdown_stats(root, "docs").unwrap();
        assert_eq!(scan.attachments, vec!["notes.txt", "shots/login.png"]);
        // Attachments never cross into the corpus the index parses.
        assert_eq!(scan.files.into_iter().map(|s| s.path).collect::<Vec<_>>(), vec!["a.md"]);
    }

    #[test]
    fn read_markdown_files_reads_exactly_the_asked_subset() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/a.md"), "alpha").unwrap();
        std::fs::write(root.join("docs/b.md"), "beta").unwrap();

        let got = read_markdown_files(root, "docs", &["b.md".to_string(), "gone.md".to_string()])
            .unwrap();
        assert_eq!(got.len(), 1, "missing files are skipped, not errors");
        assert_eq!((got[0].path.as_str(), got[0].text.as_str()), ("b.md", "beta"));

        // Jail escape is an error, not a silent skip.
        assert!(read_markdown_files(root, "docs", &["../a.md".to_string()]).is_err());
    }
}

#[cfg(test)]
mod open_file_stat_tests {
    use super::*;
    use tempfile::tempdir;

    // An open image tab keeps the signature its read came with and re-reads
    // whenever the poll's `stat_file` disagrees (AGE-284). The two have to agree
    // on an untouched file, or the tab re-reads the whole file every tick.
    #[test]
    fn a_binary_read_signs_for_what_stat_file_reports() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("shot.png"), [0x89, b'P', b'N', b'G']).unwrap();

        let read = read_file_bytes(root, "shot.png").unwrap();
        assert_eq!(read.stat, stat_file(root, "shot.png").unwrap());
        assert_eq!(read.stat.size, 4);

        std::fs::write(root.join("shot.png"), [0x89, b'P', b'N', b'G', 0, 1]).unwrap();
        assert_ne!(read.stat, stat_file(root, "shot.png").unwrap());
    }

    #[test]
    fn a_too_large_binary_still_carries_its_signature() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let f = std::fs::File::create(root.join("big.mp4")).unwrap();
        f.set_len(MAX_BINARY_BYTES + 1).unwrap();

        let read = read_file_bytes(root, "big.mp4").unwrap();
        assert!(read.too_large);
        assert_eq!(read.stat, stat_file(root, "big.mp4").unwrap());
    }
}

#[cfg(test)]
mod import_tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn import_file_copies_in_and_refuses_to_clobber() {
        let outside = tempdir().unwrap();
        let src = outside.path().join("shot.png");
        std::fs::write(&src, b"\x89PNGbytes").unwrap();

        let root_dir = tempdir().unwrap();
        let root = root_dir.path();
        std::fs::create_dir_all(root.join(".agency/issues/assets")).unwrap();

        import_file(root, &src, ".agency/issues/assets/age-1-shot.png").unwrap();
        assert_eq!(
            std::fs::read(root.join(".agency/issues/assets/age-1-shot.png")).unwrap(),
            b"\x89PNGbytes"
        );

        // Second import to the same name fails rather than overwriting — the
        // caller retries with a counter suffix.
        assert!(import_file(root, &src, ".agency/issues/assets/age-1-shot.png").is_err());
    }

    #[test]
    fn import_file_rejects_escapes_directories_and_missing_sources() {
        let outside = tempdir().unwrap();
        let src = outside.path().join("a.png");
        std::fs::write(&src, b"x").unwrap();
        let root_dir = tempdir().unwrap();
        let root = root_dir.path();

        // The destination is jailed even though the source is not.
        assert!(import_file(root, &src, "../escaped.png").is_err());
        assert!(import_file(root, &src, "/tmp/escaped.png").is_err());
        // A dropped directory is not an attachment.
        assert!(import_file(root, outside.path(), "dir.png").is_err());
        // A source that isn't there reports rather than creating an empty file.
        assert!(import_file(root, &outside.path().join("nope.png"), "nope.png").is_err());
        assert!(!root.join("nope.png").exists());
    }

    #[test]
    fn import_path_copies_a_folder_whole() {
        let outside = tempdir().unwrap();
        let src = outside.path().join("assets");
        std::fs::create_dir_all(src.join("icons")).unwrap();
        std::fs::write(src.join("a.txt"), b"a").unwrap();
        std::fs::write(src.join("icons/b.svg"), b"<svg/>").unwrap();
        std::fs::create_dir(src.join("empty")).unwrap();

        let root_dir = tempdir().unwrap();
        let root = root_dir.path();
        assert_eq!(
            import_path(root, &src, "assets").unwrap(),
            Imported { folder: true, left_out_git: false }
        );
        assert_eq!(std::fs::read(root.join("assets/a.txt")).unwrap(), b"a");
        assert_eq!(std::fs::read(root.join("assets/icons/b.svg")).unwrap(), b"<svg/>");
        assert!(root.join("assets/empty").is_dir());

        // No clobbering a folder any more than a file.
        assert!(import_path(root, &src, "assets").is_err());
        // And a file still comes in as a file.
        let file = outside.path().join("n.md");
        std::fs::write(&file, b"# n").unwrap();
        assert_eq!(
            import_path(root, &file, "n.md").unwrap(),
            Imported { folder: false, left_out_git: false }
        );
    }

    #[test]
    fn import_path_refuses_a_folder_into_its_own_subtree() {
        let root_dir = tempdir().unwrap();
        let root = root_dir.path();
        std::fs::create_dir_all(root.join("src/sub")).unwrap();
        std::fs::write(root.join("src/x.rs"), b"x").unwrap();

        let err = import_path(root, &root.join("src"), "src/sub/src").unwrap_err();
        assert!(err.to_string().contains("inside itself"), "{err}");
        assert!(!root.join("src/sub/src").exists());
        // Beside itself is fine.
        import_path(root, &root.join("src"), "src 2").unwrap();
        assert!(root.join("src 2/x.rs").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn import_path_recreates_links_and_leaves_nothing_on_failure() {
        let outside = tempdir().unwrap();
        let src = outside.path().join("d");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("f"), b"f").unwrap();
        std::os::unix::fs::symlink("f", src.join("link")).unwrap();

        let root_dir = tempdir().unwrap();
        let root = root_dir.path();
        import_path(root, &src, "d").unwrap();
        assert_eq!(std::fs::read_link(root.join("d/link")).unwrap(), Path::new("f"));

        // An unreadable file fails the copy itself, after `d2` and whatever was
        // listed before it are written; what was written is removed. A file,
        // not a folder: the stat-only walk before the copy can size a locked
        // file but not list a locked folder, so a locked folder is refused
        // before anything is written and never reaches the cleanup at all.
        // Root ignores permissions, so there is nothing to observe there.
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir(src.join("sub")).unwrap();
        std::fs::write(src.join("sub/g"), b"g").unwrap();
        let locked = src.join("sub/locked");
        std::fs::write(&locked, b"secret").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&locked).is_err() {
            let err = import_path(root, &src, "d2").unwrap_err();
            assert!(err.to_string().contains("sub/locked"), "names the entry: {err}");
            assert!(!root.join("d2").exists());
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn import_path_refuses_a_named_pipe_before_writing_anything() {
        let outside = tempdir().unwrap();
        let src = outside.path().join("d");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("f"), b"f").unwrap();
        let pipe = src.join("p");
        assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());

        let root_dir = tempdir().unwrap();
        let root = root_dir.path();
        let err = import_path(root, &src, "d").unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
        assert!(!root.join("d").exists());
        // `copy_path` goes through `copy_tree`, which refuses it as well.
        std::fs::create_dir(root.join("in")).unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(root.join("in/p"))
            .status()
            .unwrap()
            .success());
        assert!(copy_path(root, "in", "out").is_err());
    }

    #[test]
    fn import_path_leaves_git_out_at_any_depth_and_says_so() {
        let outside = tempdir().unwrap();
        let src = outside.path().join("clone");
        std::fs::create_dir_all(src.join(".git/objects")).unwrap();
        std::fs::write(src.join(".git/HEAD"), b"ref: refs/heads/main").unwrap();
        std::fs::create_dir(src.join("vendored")).unwrap();
        // A submodule's `.git` is a file pointing at the gitdir.
        std::fs::write(src.join("vendored/.git"), b"gitdir: ../.git/modules/v").unwrap();
        std::fs::write(src.join("vendored/lib.rs"), b"fn f() {}").unwrap();
        std::fs::write(src.join(".gitignore"), b"target/").unwrap();

        let root_dir = tempdir().unwrap();
        let root = root_dir.path();
        assert_eq!(
            import_path(root, &src, "clone").unwrap(),
            Imported { folder: true, left_out_git: true }
        );
        assert!(!root.join("clone/.git").exists());
        assert!(!root.join("clone/vendored/.git").exists());
        assert!(root.join("clone/vendored/lib.rs").is_file());
        // Only `.git` itself: its neighbours keep their dots.
        assert!(root.join("clone/.gitignore").is_file());
    }

    #[test]
    fn import_path_holds_a_drop_to_one_cap_file_or_folder() {
        let root_dir = tempdir().unwrap();
        let root = root_dir.path();
        // Sparse, so the refusals cost no disk: only the length is read before
        // them.
        let sized = |path: &Path, len: u64| {
            std::fs::File::create(path).unwrap().set_len(len).unwrap();
        };
        let outside = tempdir().unwrap();

        // Past `import_file`'s in-memory cap, which issue attachments keep, but
        // not the drop's: it comes in alone and inside a folder alike.
        let big = outside.path().join("big.mov");
        sized(&big, MAX_BINARY_BYTES + 1);
        assert!(import_file(root, &big, "attached.mov").is_err());
        assert_eq!(
            import_path(root, &big, "big.mov").unwrap(),
            Imported { folder: false, left_out_git: false }
        );
        assert_eq!(std::fs::metadata(root.join("big.mov")).unwrap().len(), MAX_BINARY_BYTES + 1);
        let one = outside.path().join("one");
        std::fs::create_dir(&one).unwrap();
        sized(&one.join("big.mov"), MAX_BINARY_BYTES + 1);
        import_path(root, &one, "one").unwrap();
        assert!(root.join("one/big.mov").is_file());

        // Past the drop's cap: a file alone...
        let huge = outside.path().join("huge.bin");
        sized(&huge, MAX_IMPORT_BYTES + 1);
        let err = import_path(root, &huge, "huge.bin").unwrap_err();
        assert!(err.to_string().contains("too large"), "{err}");
        assert!(!root.join("huge.bin").exists());

        // ...and a folder whose files are each well under it.
        let many = outside.path().join("many");
        std::fs::create_dir(&many).unwrap();
        for i in 0..=(MAX_IMPORT_BYTES / MAX_BINARY_BYTES) {
            sized(&many.join(format!("{i}.bin")), MAX_BINARY_BYTES);
        }
        let err = import_path(root, &many, "many").unwrap_err();
        assert!(err.to_string().contains("folder too large"), "{err}");
        assert!(!root.join("many").exists());
    }

    #[cfg(unix)]
    #[test]
    fn import_path_refuses_a_lone_named_pipe() {
        let outside = tempdir().unwrap();
        let pipe = outside.path().join("p");
        assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());
        let root_dir = tempdir().unwrap();
        assert!(import_path(root_dir.path(), &pipe, "p").is_err());
        assert!(!root_dir.path().join("p").exists());
    }
}

#[cfg(test)]
mod gitignore_tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn add_to_gitignore_anchors_creates_and_dedupes() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("secret.env"), "x").unwrap();
        std::fs::create_dir(root.join("build")).unwrap();

        // First add creates the file with an anchored file pattern.
        assert!(add_to_gitignore(root, "secret.env").unwrap());
        let gi = std::fs::read_to_string(root.join(".gitignore")).unwrap();
        assert_eq!(gi, "/secret.env\n");

        // A directory gets a trailing slash.
        assert!(add_to_gitignore(root, "build").unwrap());
        let gi = std::fs::read_to_string(root.join(".gitignore")).unwrap();
        assert_eq!(gi, "/secret.env\n/build/\n");

        // Re-adding an existing pattern is a no-op and reports false.
        assert!(!add_to_gitignore(root, "secret.env").unwrap());
        assert_eq!(
            std::fs::read_to_string(root.join(".gitignore")).unwrap(),
            "/secret.env\n/build/\n"
        );
    }

    #[test]
    fn add_to_gitignore_appends_a_newline_when_missing() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".gitignore"), "node_modules").unwrap(); // no trailing newline
        std::fs::write(root.join("a.log"), "x").unwrap();

        add_to_gitignore(root, "a.log").unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join(".gitignore")).unwrap(),
            "node_modules\n/a.log\n"
        );
    }

    #[test]
    fn add_to_gitignore_writes_one_slash_for_a_git_status_folder_path() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join(".npm-cache")).unwrap();

        // The changes panel passes a collapsed untracked folder as git status
        // prints it. The trailing slash used to reach the pattern, giving
        // "/.npm-cache//", which ignores nothing.
        assert!(add_to_gitignore(root, ".npm-cache/").unwrap());
        assert_eq!(std::fs::read_to_string(root.join(".gitignore")).unwrap(), "/.npm-cache/\n");

        // The same folder, however the caller spells it, is already ignored.
        assert!(!add_to_gitignore(root, ".npm-cache").unwrap());
        assert!(!add_to_gitignore(root, ".npm-cache/").unwrap());
    }

    #[test]
    fn add_to_gitignore_trusts_a_trailing_slash_over_a_missing_folder() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        // Deleted between the status poll and the click: nothing is on disk to
        // ask, so the slash git printed is the only is-a-directory evidence.
        assert!(add_to_gitignore(root, "gone/").unwrap());
        assert_eq!(std::fs::read_to_string(root.join(".gitignore")).unwrap(), "/gone/\n");
    }

    #[test]
    fn add_to_gitignore_refuses_the_root() {
        let dir = tempdir().unwrap();
        assert!(add_to_gitignore(dir.path(), "/").is_err());
        assert!(add_to_gitignore(dir.path(), "").is_err());
        assert!(!dir.path().join(".gitignore").exists());
    }

    #[test]
    fn ignore_line_covers_the_equivalent_spellings_only() {
        // Every spelling of the same folder counts as already ignored.
        for line in ["/build/", "/build", "build/", "build", "  build/  "] {
            assert!(ignore_line_covers(line, "build", true), "{line}");
        }
        // A trailing slash restricts a pattern to directories.
        assert!(ignore_line_covers("build", "build", false));
        assert!(!ignore_line_covers("build/", "build", false));

        // An unanchored single-segment line matches at any depth; an anchored
        // one, or one with an interior slash, matches only where it points.
        assert!(ignore_line_covers("node_modules/", "ui/node_modules", true));
        assert!(!ignore_line_covers("/node_modules/", "ui/node_modules", true));
        assert!(ignore_line_covers("ui/node_modules", "ui/node_modules", true));
        assert!(!ignore_line_covers("api/node_modules", "ui/node_modules", true));

        // A near miss is not a match.
        assert!(!ignore_line_covers("build2", "build", true));
        assert!(!ignore_line_covers("", "build", true));

        // Comments, negations and wildcards are left for git to judge.
        assert!(!ignore_line_covers("#build", "build", true));
        assert!(!ignore_line_covers("!build", "build", true));
        assert!(!ignore_line_covers("*.log", "a.log", false));
    }
}

#[cfg(test)]
mod task_tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn scan_tasks_finds_checkboxes_with_lines_and_text() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("docs")).unwrap();
        std::fs::write(
            root.join("docs/todo.md"),
            "# Todo\n\n- [ ] call the bank\n- [x] done thing\n  * [ ] indented star\n- not a task\n- [z] bad marker\n",
        )
        .unwrap();

        let hits = scan_tasks(root, "docs").unwrap();
        assert_eq!(
            hits,
            vec![
                TaskHit {
                    path: "todo.md".into(),
                    line: 2,
                    checked: false,
                    text: "call the bank".into()
                },
                TaskHit {
                    path: "todo.md".into(),
                    line: 3,
                    checked: true,
                    text: "done thing".into()
                },
                TaskHit {
                    path: "todo.md".into(),
                    line: 4,
                    checked: false,
                    text: "indented star".into()
                },
            ]
        );
    }

    #[test]
    fn scan_tasks_skips_fenced_blocks_and_non_corpus_files() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("note.md"), "```\n- [ ] in code\n```\n- [ ] real\n").unwrap();
        std::fs::write(root.join("script.sh"), "- [ ] not markdown\n").unwrap();
        std::fs::create_dir(root.join(".hidden")).unwrap();
        std::fs::write(root.join(".hidden/x.md"), "- [ ] hidden\n").unwrap();

        // Workspace-vault style: rel_dir "" walks the root.
        let hits = scan_tasks(root, "").unwrap();
        assert_eq!(
            hits,
            vec![TaskHit { path: "note.md".into(), line: 3, checked: false, text: "real".into() }]
        );
    }

    #[test]
    fn toggle_task_flips_in_place_and_preserves_the_rest() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let filler = "filler line\n".repeat(200);
        let text = format!("# T\n{filler}- [ ] the task  \ntail\n");
        std::fs::write(root.join("n.md"), &text).unwrap();

        assert!(toggle_task(root, "", "n.md", 201, true).unwrap());
        let after = std::fs::read_to_string(root.join("n.md")).unwrap();
        assert_eq!(after, text.replace("- [ ] the task  ", "- [x] the task  "));

        assert!(toggle_task(root, "", "n.md", 201, false).unwrap());
        assert_eq!(std::fs::read_to_string(root.join("n.md")).unwrap(), text);
    }

    #[test]
    fn toggle_task_refuses_stale_or_invalid_lines() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let text = "- [ ] a\nplain\n";
        std::fs::write(root.join("n.md"), text).unwrap();

        // Line is not a task.
        assert!(!toggle_task(root, "", "n.md", 1, true).unwrap());
        // Line out of range.
        assert!(!toggle_task(root, "", "n.md", 99, true).unwrap());
        // Already in the requested state (caller's view was stale).
        assert!(!toggle_task(root, "", "n.md", 0, false).unwrap());
        // Nothing was written by any refusal.
        assert_eq!(std::fs::read_to_string(root.join("n.md")).unwrap(), text);
    }
}
