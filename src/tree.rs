//! The installable file tree.
//!
//! Decoding an archive produces a [`FileTree`]: file paths relative to the
//! tree root, independent of the machine that will receive them. `--alias`
//! and executable-bit inference are applied here, while everything is still in
//! memory, so the local and SSH writers share a single code path.

use crate::error::{Result, bail};
use crate::path::{
    dirname, executable, get_filename, is_executable, is_license_file, is_skip, maybe_executable,
    name_no_ext,
};
use easy_archive::{Fmt, clean};
use guess_target::guess_target;
use std::collections::HashMap;
use tracing::trace;

/// How many link hops are followed before a link is given up as a cycle.
const MAX_LINK_HOPS: usize = 8;

/// Lowest [`guess_target`] rank that proves a file name carries a platform
/// suffix.
///
/// Ranks are 20–30 for a target triple, 5–15 for an OS + architecture pair
/// (7 and up when anchored to the end of the name) and 1–2 for a single word.
/// A suffix is only stripped from an executable when at least OS and
/// architecture were recognised, so `tool-x86_64` (rank 1) keeps its name.
const MIN_PLATFORM_RANK: u32 = 7;

/// One file inside a [`FileTree`].
#[derive(Debug, Clone)]
pub(crate) struct TreeFile {
    /// Path relative to the tree root (`/`-separated, never absolute).
    pub(crate) path: String,
    /// Original path inside the archive; used to classify the entry.
    pub(crate) origin_path: String,
    /// Unix mode recorded by the archive, when it has one.
    pub(crate) mode: Option<u32>,
    /// Link target when the entry is a symbolic link; `data` is empty then.
    pub(crate) link_target: Option<String>,
    pub(crate) data: Vec<u8>,
}

impl TreeFile {
    pub(crate) fn size(&self) -> u64 {
        self.data.len() as u64
    }
}

/// A decoded archive, ready to be written.
#[derive(Debug)]
pub(crate) struct FileTree {
    pub(crate) files: Vec<TreeFile>,
    /// Tool name used to name the install directory of multi-file trees.
    pub(crate) name: String,
}

/// Decode `bytes` into a relative [`FileTree`].
///
/// An archive whose only entry is another archive (for example
/// `tool.tar.gz` holding `tool.tar.zst`) is unwrapped recursively; the inner
/// name then names the install directory.
pub(crate) fn decode(bytes: Vec<u8>, fmt: Fmt, name: &str) -> Result<FileTree> {
    let mut entries = extract(bytes, fmt)?;
    check_paths(entries.iter().map(|entry| entry.path.as_str()))?;

    // Single-file formats such as plain gzip may omit the original file name
    // from their header, leaving an empty path. Use the caller-supplied name
    // (derived from the URL) instead.
    for entry in &mut entries {
        if entry.path.is_empty() && !entry.is_dir {
            entry.path = name.to_string();
        }
    }

    if let [first] = entries.as_slice()
        && let Some(inner_fmt) = Fmt::guess(&first.path)
    {
        let inner = name_no_ext(&get_filename(&first.path));
        let inner_name = guess_target(&inner).pop().map_or(inner, |i| i.name);
        trace!(
            "nested archive: outer={name}, inner={}, tool={inner_name}",
            first.path
        );
        return decode(first.buffer.clone(), inner_fmt, &inner_name);
    }

    let files: Vec<_> = entries.into_iter().filter(|entry| !entry.is_dir).collect();
    let paths: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
    let prefix_len = get_common_prefix_len(&paths);

    Ok(FileTree {
        files: files
            .into_iter()
            .map(|entry| TreeFile {
                path: entry.path[prefix_len..].to_string(),
                origin_path: entry.path,
                mode: entry.mode,
                link_target: entry.link_target,
                data: entry.buffer,
            })
            .collect(),
        name: name.to_string(),
    })
}

/// Whether the link at `link_path` points inside `dir`.
///
/// Archives are untrusted input: a link that leaves the install directory can
/// be used to redirect the entries that follow it (write `link/passwd` and the
/// bytes land outside), so such links are never created.
pub(crate) fn link_stays_inside(dir: &str, link_path: &str, target: &str) -> bool {
    // Absolute targets (including Windows drive paths) cannot be checked
    // against the install directory, so they are refused as well.
    if target.starts_with('/') || target.contains(':') {
        return false;
    }
    let dir = clean(dir);
    let resolved = clean(&format!("{}{}", dirname(link_path), target));
    resolved == dir || resolved.starts_with(&format!("{dir}/"))
}

/// The entry that carries the content of `link`, following chains.
///
/// Handles `a -> b -> c` and `./`/`../` segments inside the tree. Returns
/// `None` for targets that leave the tree, or that only point at each other:
/// those cannot be materialised without the original file.
pub(crate) fn link_donor(files: &[TreeFile], link: &TreeFile) -> Option<usize> {
    let index: HashMap<&str, usize> = files
        .iter()
        .enumerate()
        .map(|(i, file)| (file.path.as_str(), i))
        .collect();

    let mut current = link;
    for _ in 0..MAX_LINK_HOPS {
        let target = current.link_target.as_deref()?;
        let path = clean(&format!("{}{}", dirname(&current.path), target));
        let found = *index.get(path.as_str())?;
        let donor = &files[found];
        // Only an entry with content can be copied; anything else is another
        // hop in the chain.
        if donor.link_target.is_none() {
            return Some(found);
        }
        current = donor;
    }
    None
}

/// Decode an archive and drop the macOS resource-fork mirror, which must never
/// be installed.
fn extract(bytes: Vec<u8>, fmt: Fmt) -> Result<Vec<easy_archive::File>> {
    Ok(fmt
        .decode(bytes)?
        .into_iter()
        .filter(|file| !file.path.starts_with("__MACOSX"))
        .collect())
}

/// Reject archive entries that escape the install directory.
///
/// Archives are untrusted input: a `..` segment would make the install write
/// outside the target directory, so the whole archive is refused before
/// anything is written.
fn check_paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> Result<()> {
    for path in paths {
        if path.split(['/', '\\']).any(|segment| segment == "..") {
            bail!(
                "refusing to install '{path}': the archive contains a path that escapes the install directory"
            );
        }
    }
    Ok(())
}

/// Byte length of the directory prefix shared by every path in `list`,
/// including the trailing separator.
fn get_common_prefix_len(list: &[&str]) -> usize {
    if list.is_empty() {
        return 0;
    }

    if list.len() == 1 {
        return match list[0].rfind('/') {
            Some(i) => i + 1,
            None => 0,
        };
    }

    let parts: Vec<Vec<&str>> = list.iter().map(|i| i.split('/').collect()).collect();
    let max_len = parts.iter().map(|p| p.len()).max().unwrap_or(0);

    let mut prefix = 0;
    while prefix < max_len {
        let first = parts[0].get(prefix).unwrap_or(&"");
        if parts.iter().any(|p| p.get(prefix).unwrap_or(&"") != first) {
            break;
        }
        prefix += 1;
    }

    if prefix == 0 {
        return 0;
    }
    parts[0][..prefix].join("/").len() + 1
}

/// Rename the installed file (or the single executable of a multi-file tree)
/// to `alias`, keeping its directory and extension.
pub(crate) fn rename_alias(files: &mut [TreeFile], alias: &str) {
    // A lone file is renamed whatever it is (a `.deb`, a script, …); in a
    // bundle only the single executable is picked, since renaming a library
    // or a licence would be arbitrary.
    let index = if files.len() == 1 {
        Some(0)
    } else {
        single_executable(files)
    };
    if let Some(index) = index {
        rename_stem(files, index, alias);
    }
}

/// Simplify the executable's name to the tool name.
///
/// A release asset is usually called `<tool>-<platform>`
/// (`lumen-cli-x86_64-pc-windows-msvc.exe`, `nova-windows-amd64.exe`). The
/// platform suffix is redundant once the file sits in the install directory,
/// so the executable is renamed to `tool` plus its original extension.
///
/// Only when the tree holds **exactly one** executable and `guess_target`
/// recognises a platform suffix with a confident rank; companion files
/// (`denort.dll`, `vcruntime140.dll`) and ambiguous names are left alone.
pub(crate) fn simplify_tool_name(files: &mut [TreeFile], tool: &str) {
    if tool.is_empty() {
        return;
    }
    let Some(index) = single_executable(files) else {
        return;
    };

    let stem = name_no_ext(&get_filename(&files[index].path));
    let confident = guess_target(&stem)
        .iter()
        .any(|guess| guess.rank >= MIN_PLATFORM_RANK && guess.name.eq_ignore_ascii_case(tool));
    if confident {
        rename_stem(files, index, tool);
    }
}

/// Rename `files[index]` to `stem` + its original extension, keeping its
/// directory.
///
/// Returns `false` when the result would be the same path or clobber another
/// entry of the tree.
fn rename_stem(files: &mut [TreeFile], index: usize, stem: &str) -> bool {
    let name = get_filename(&files[index].path);
    let old_stem = name_no_ext(&name);
    let ext = &name[old_stem.len()..];

    let (dir, _) = split_dir(&files[index].path);
    let renamed = format!("{stem}{ext}");
    let path = match dir {
        "" => clean(&renamed),
        dir => clean(&format!("{dir}{renamed}")),
    };

    let taken = files
        .iter()
        .enumerate()
        .any(|(i, file)| i != index && file.path == path);
    if path == files[index].path || taken {
        return false;
    }
    files[index].path = path;
    true
}

/// The only executable entry of the tree, or `None` when there is none or
/// more than one.
///
/// An entry counts as executable when its name or its recorded mode says so;
/// otherwise a lone extensionless file is taken as the binary, which covers
/// archives that carry no modes at all.
fn single_executable(files: &[TreeFile]) -> Option<usize> {
    let named: Vec<usize> = candidates(files, |file, name| executable(name, &file.mode)).collect();
    match named.as_slice() {
        [index] => Some(*index),
        [] => {
            let plain: Vec<usize> = candidates(files, |_, name| !name.contains('.')).collect();
            match plain.as_slice() {
                [index] => Some(*index),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Indices of the tree entries that may be the executable, excluding licences,
/// skipped files and symbolic links.
fn candidates<'a>(
    files: &'a [TreeFile],
    keep: impl Fn(&TreeFile, &str) -> bool + 'a,
) -> impl Iterator<Item = usize> + 'a {
    files.iter().enumerate().filter_map(move |(index, file)| {
        if file.link_target.is_some() {
            return None;
        }
        let name = get_filename(&file.origin_path);
        if is_license_file(&name) || is_skip(&name) {
            return None;
        }
        keep(file, &name).then_some(index)
    })
}

/// Split `path` into a directory part (with trailing `/`) and a file name.
fn split_dir(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(i) => (&path[..=i], &path[i + 1..]),
        None => ("", path),
    }
}

/// If the archive recorded no execute bit anywhere, mark the single plausible
/// executable candidate as executable.
pub(crate) fn guess_executable(files: &mut [TreeFile]) {
    if files
        .iter()
        .any(|file| is_executable(file.mode.unwrap_or(0)))
    {
        return;
    }

    if let Some(index) = single_executable(files) {
        files[index].mode = Some(0o755);
        return;
    }

    let maybe: Vec<usize> = files
        .iter()
        .enumerate()
        .filter(|(_, file)| maybe_executable(&file.origin_path))
        .map(|(index, _)| index)
        .collect();

    if let [index] = maybe.as_slice() {
        files[*index].mode = Some(0o755);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, mode: Option<u32>) -> TreeFile {
        TreeFile {
            path: path.to_string(),
            origin_path: path.to_string(),
            mode,
            link_target: None,
            data: Vec::new(),
        }
    }

    #[test]
    fn strips_the_common_directory() {
        assert_eq!(get_common_prefix_len(&["/a/ab/c", "/a/ad", "/a/ab/d"]), 3);
        assert_eq!(get_common_prefix_len(&["a"]), 0);
        assert_eq!(get_common_prefix_len(&["/a"]), 1);
        assert_eq!(get_common_prefix_len(&["/a/b"]), 3);
        assert_eq!(get_common_prefix_len(&[]), 0);
    }

    /// Symbolic links arrive with their target recorded, so the content of the
    /// entry they point at is used exactly instead of being guessed.
    #[test]
    fn links_resolve_to_the_recorded_target() {
        let mut files = vec![
            link("lib/libicuuc.so.78", "libicuuc.so.78.3"),
            link("lib/libicuuc.so", "libicuuc.so.78"),
            file("lib/libicuuc.so.78.3", Some(0o644)),
            file("lib/libicuuc.so.78.3.1", Some(0o644)),
        ];
        files[2].data = b"ELF".to_vec();
        files[3].data = b"ELF-V2".to_vec();

        // Same directory, relative target.
        assert_eq!(link_donor(&files, &files[0]), Some(2));
        // Chain: `libicuuc.so` -> `libicuuc.so.78` -> `libicuuc.so.78.3`.
        assert_eq!(link_donor(&files, &files[1]), Some(2));

        // `../` segments are resolved inside the tree.
        let mut files = vec![
            file("lib/libfoo.so.1", None),
            link("bin/libfoo.so.1", "../lib/libfoo.so.1"),
        ];
        files[0].data = b"ELF".to_vec();
        assert_eq!(link_donor(&files, &files[1]), Some(0));

        // A target outside the tree, or a cycle, has no content to copy.
        let dangling = vec![link("lib/libmissing.so.1", "../../etc/passwd")];
        assert_eq!(link_donor(&dangling, &dangling[0]), None);
        let cycle = vec![link("a", "b"), link("b", "a")];
        assert_eq!(link_donor(&cycle, &cycle[0]), None);
    }

    fn link(path: &str, target: &str) -> TreeFile {
        TreeFile {
            link_target: Some(target.to_string()),
            ..file(path, Some(0o777))
        }
    }

    /// Links may not escape the install directory: they could redirect the
    /// entries that follow them.
    #[test]
    fn only_links_inside_the_install_dir_are_created() {
        let dir = "C:/Users/Admin/.ei/tool";
        for (link_path, target, expected) in [
            ("lib/libfoo.so.1", "libfoo.so.1.2.3", true),
            ("docs/libdir", "../lib", true),
            ("pack/escape", "../../secret", false),
            ("abs", "/etc", false),
            ("drive", "C:/Windows", false),
        ] {
            let link_path = format!("{dir}/{link_path}");
            assert_eq!(
                link_stays_inside(dir, &link_path, target),
                expected,
                "{link_path} -> {target}"
            );
        }
    }

    /// A `..` segment is the only thing rejected; ordinary relative paths,
    /// including names that merely contain dots, are accepted.
    #[test]
    fn rejects_escaping_paths() {
        check_paths(["tool", "bin/tool", "./tool", "a..b/c"]).expect("relative paths are fine");

        for path in ["../evil", "bin/../../evil", "..\\evil", "bin\\..\\evil"] {
            let error = check_paths([path]).expect_err(path);
            assert!(
                error.to_string().contains("escapes the install directory"),
                "{path}: {error}"
            );
        }
    }

    #[test]
    fn alias_keeps_directory_and_extension() {
        let mut files = vec![file("bin/tool-x86_64.deb", Some(0o755))];
        rename_alias(&mut files, "renamed");
        assert_eq!(files[0].path, "bin/renamed.deb");

        // A root-level file keeps its root.
        let mut files = vec![file("tool", Some(0o755))];
        rename_alias(&mut files, "renamed");
        assert_eq!(files[0].path, "renamed");

        // Archive entries carry the platform; the tool name replaces it while
        // the extension stays (a `nova-windows-amd64.exe` zip entry).
        let mut files = vec![file("nova-windows-amd64.exe", Some(0o755))];
        rename_alias(&mut files, "nova");
        assert_eq!(files[0].path, "nova.exe");
    }

    #[test]
    fn alias_only_renames_the_single_executable() {
        let mut files = vec![
            file("readme.txt", None),
            file("tool", Some(0o755)),
            file("lib.so", None),
        ];
        rename_alias(&mut files, "renamed");
        assert_eq!(files[1].path, "renamed");
        assert_eq!(files[0].path, "readme.txt");

        // A bundle whose only executable is a Windows `.exe` (and whose archive
        // may carry no Unix modes): `--alias` finds it with the same rule
        // `simplify_tool_name` uses and keeps the directory and extension.
        let mut files = vec![
            file("openssl/bin/libcrypto-3-x64.dll", None),
            file("LICENSE", None),
            file("lumen-cli-x86_64-pc-windows-msvc.exe", None),
        ];
        rename_alias(&mut files, "lucli");
        assert_eq!(files[2].path, "lucli.exe");
        assert_eq!(files[0].path, "openssl/bin/libcrypto-3-x64.dll");
        assert_eq!(files[1].path, "LICENSE");
    }

    /// An archive entry that names the tool plus a platform becomes the tool
    /// name; an unrelated entry keeps its own name.
    #[test]
    fn single_executable_is_named_after_the_tool() {
        let mut files = vec![file("nova-windows-amd64.exe", Some(0o755))];
        simplify_tool_name(&mut files, "nova");
        assert_eq!(files[0].path, "nova.exe");

        // Already the tool name: untouched.
        let mut files = vec![file("deno.exe", Some(0o755))];
        simplify_tool_name(&mut files, "deno");
        assert_eq!(files[0].path, "deno.exe");

        // Does not identify as the tool: keep it (`denort.dll` must not become
        // `libdenort`).
        let mut files = vec![file("denort.dll", Some(0o755))];
        simplify_tool_name(&mut files, "libdenort");
        assert_eq!(files[0].path, "denort.dll");

        // The directory and extension are kept.
        let mut files = vec![file("bin/tool-x86_64-unknown-linux-gnu", Some(0o755))];
        simplify_tool_name(&mut files, "tool");
        assert_eq!(files[0].path, "bin/tool");
    }

    /// A bundle ships the tool next to its shared libraries and licences: the
    /// only executable still loses its platform suffix, the companions keep
    /// their names.
    #[test]
    fn multi_file_bundle_simplifies_the_only_executable() {
        let mut files = vec![
            file("lumen-cli-x86_64-pc-windows-msvc.exe", None),
            file("vcruntime140.dll", None),
            file("openssl/bin/libcrypto-3-x64.dll", None),
            file("openssl/licenses/LICENSE.txt", None),
        ];
        simplify_tool_name(&mut files, "lumen-cli");
        assert_eq!(files[0].path, "lumen-cli.exe");
        assert_eq!(files[1].path, "vcruntime140.dll");
        assert_eq!(files[2].path, "openssl/bin/libcrypto-3-x64.dll");
        assert_eq!(files[3].path, "openssl/licenses/LICENSE.txt");

        // Two executables: ambiguous, nothing is renamed.
        let mut files = vec![
            file("tool-x86_64-pc-windows-msvc.exe", None),
            file("tool-helper.exe", None),
        ];
        simplify_tool_name(&mut files, "tool");
        assert_eq!(files[0].path, "tool-x86_64-pc-windows-msvc.exe");
        assert_eq!(files[1].path, "tool-helper.exe");

        // A licence without extension is not an executable candidate.
        let mut files = vec![
            file("tool-x86_64-pc-windows-msvc.exe", None),
            file("LICENSE", None),
        ];
        simplify_tool_name(&mut files, "tool");
        assert_eq!(files[0].path, "tool.exe");
    }

    /// A low-confidence guess (architecture only) is not enough to strip the
    /// suffix; the name may be a coincidence rather than a platform label.
    #[test]
    fn weak_guess_keeps_the_name() {
        // `x86_64` alone is rank 1, below the threshold.
        let mut files = vec![file("tool-x86_64", Some(0o755))];
        simplify_tool_name(&mut files, "tool");
        assert_eq!(files[0].path, "tool-x86_64");

        // Full triple (rank 30) is confident.
        let mut files = vec![file("tool-x86_64-pc-windows-msvc.exe", None)];
        simplify_tool_name(&mut files, "tool");
        assert_eq!(files[0].path, "tool.exe");
    }

    /// Naming precedence: the automatic platform strip runs first and
    /// `--alias` overrides it afterwards.
    #[test]
    fn alias_overrides_the_automatic_name() {
        let mut files = vec![
            file("lumen-cli-x86_64-pc-windows-msvc.exe", None),
            file("vcruntime140.dll", None),
        ];
        simplify_tool_name(&mut files, "lumen-cli");
        assert_eq!(files[0].path, "lumen-cli.exe");
        rename_alias(&mut files, "lucli");
        assert_eq!(files[0].path, "lucli.exe");
        assert_eq!(files[1].path, "vcruntime140.dll");
    }

    /// `ladybird-js` ships a `COMMIT` file next to `bin/js`: the bundle still
    /// has exactly one executable, so `--alias` renames it (regression: the
    /// metadata file made the tree look ambiguous and `bin/js` kept its name).
    #[test]
    fn metadata_next_to_the_binary_does_not_hide_it() {
        let mut files = vec![
            file("COMMIT", Some(0o644)),
            file("bin/js", Some(0o755)),
            file("lib/libicudata.so.78.3", Some(0o644)),
        ];
        rename_alias(&mut files, "ladybird");
        assert_eq!(files[0].path, "COMMIT");
        assert_eq!(files[1].path, "bin/ladybird");
    }

    #[test]
    fn guesses_the_executable_when_no_mode_is_set() {
        let mut files = vec![file("tool", None), file("README.md", None)];
        guess_executable(&mut files);
        assert_eq!(files[0].mode, Some(0o755));

        // An existing execute bit is never overridden.
        let mut files = vec![file("tool", Some(0o644)), file("other", None)];
        guess_executable(&mut files);
        assert_eq!(files[0].mode, Some(0o644));
        assert_eq!(files[1].mode, None);
    }
}
