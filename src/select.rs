//! Artifact selection.
//!
//! Every source eventually produces a set of available assets. This module
//! applies the user's filters and picks the assets for the requested platform:
//!
//! 1. `--regex` matches the original file name directly and is the sole
//!    authority (exactly one match required).
//! 2. `--name` keeps only assets whose inferred tool name matches.
//! 3. The target triple is matched exactly first, then through a compatible
//!    ABI (msvc↔gnu, musl↔gnu) and finally, with `--fuzzy`, by arch+os.
//! 4. The best ranked asset per tool name wins.

use crate::InstallConfig;
use crate::artifact::{Artifact, Kind};
use crate::error::{Context, Result, bail};
use crate::manifest::{Artifact as ManifestArtifact, DistManifest};
use crate::path::{
    ends_with_exe, get_filename, is_archive_file, is_skip, name_no_ext, replace_filename,
};
use github_proxy::artifacts::{GhArtifact, GhArtifacts};
use github_proxy::{Proxy, Resource};
use guess_target::{Abi, Arch, Os, Target, guess_target};
use regex::Regex;
use std::str::FromStr;
use std::sync::LazyLock;

/// Rank penalty for a non-exact match, so exact matches always win.
const RANK_PENALTY: u32 = 1;

/// One selected candidate: tool name, published file name, and URL.
type Candidate = (String, String, String);

/// Select the artifacts to install from a list of release assets.
pub(crate) fn from_assets(artifacts: GhArtifacts, config: &InstallConfig) -> Result<Vec<Artifact>> {
    let ranked = rank_assets(artifacts, config)?;
    Ok(filter_alias(ranked, config)
        .into_iter()
        .map(|(name, file, url)| {
            // Archives are unpacked; everything else is written as-is. Deciding
            // from the published file name keeps the original name of a single
            // file (an ISO must not lose its extension, or gain `.exe`), and
            // works for API URLs such as `…/artifacts/123/zip`.
            let kind = if is_archive_file(&file) {
                Kind::Auto
            } else {
                Kind::Single
            };
            Artifact::new(name, url, kind).with_file(file)
        })
        .collect())
}

/// Select the artifacts declared by a dist-manifest.
///
/// Exact target matches win over ABI-compatible ones across the whole
/// manifest, independent of `BTreeMap` iteration order.
pub(crate) fn from_manifest(
    url: &str,
    manifest: &DistManifest,
    config: &InstallConfig,
) -> Result<Vec<Artifact>> {
    let targets = requested_targets(config)?;
    let mut exact = Vec::new();
    let mut compatible = Vec::new();

    for (key, artifact) in &manifest.artifacts {
        if !manifest_eligible(key, artifact, &targets) {
            continue;
        }
        if artifact
            .target_triples
            .iter()
            .any(|triple| targets.iter().any(|target| target.to_str() == triple))
        {
            exact.push(manifest_candidate(url, key, artifact));
        } else if config.abi.is_none()
            && artifact.target_triples.iter().any(|triple| {
                Target::from_str(triple)
                    .is_ok_and(|asset| targets.iter().any(|t| compatible_abi(&asset, t)))
            })
        {
            compatible.push(manifest_candidate(url, key, artifact));
        }
    }

    let selected = if exact.is_empty() { compatible } else { exact };
    Ok(filter_alias(selected, config)
        .into_iter()
        .map(|(name, file, url)| Artifact::new(name, url, Kind::Auto).with_file(file))
        .collect())
}

/// Requested targets, failing when the component filters match no known
/// triple.
fn requested_targets(config: &InstallConfig) -> Result<Vec<Target>> {
    let targets = config.targets();
    if targets.is_empty() {
        bail!(
            "no known target matches {}; check the --os/--arch/--vendor/--abi combination",
            config.describe_platform_filter()
        );
    }
    Ok(targets)
}

/// Print the "no asset found" message, listing available assets when known.
pub(crate) fn not_found(url: &str, config: &InstallConfig, available: Option<&[String]>) {
    if config.quiet {
        return;
    }

    let targets = config.targets();
    let target_str = targets
        .iter()
        .map(|target| target.to_str())
        .collect::<Vec<_>>()
        .join(", ");

    let active_filters: Vec<String> = [
        (!config.name.is_empty()).then(|| format!("--name {}", config.name.join(","))),
        config
            .alias
            .as_ref()
            .map(|alias| format!("--alias {alias}")),
        config
            .regex
            .as_ref()
            .map(|regex| format!("--regex {regex}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    let filter_hint = if active_filters.is_empty() {
        String::new()
    } else {
        format!(" (with {})", active_filters.join(", "))
    };

    println!("No {target_str} asset found in {url}{filter_hint}");

    let Some(names) = available else { return };
    if names.is_empty() {
        return;
    }

    // Checksum manifests and other release metadata cannot be installed;
    // listing them next to the real assets only adds noise.
    let listed: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|name| !is_skip(name))
        .collect();
    if listed.is_empty() {
        return;
    }

    // (stem, tool name, target)
    let mut rows: Vec<(String, String, String)> = Vec::new();
    for name in listed {
        let stem = name_no_ext(name);
        let guesses = guess_target(&stem);
        if guesses.is_empty() {
            rows.push((stem.clone(), stem, String::new()));
        } else {
            for guess in guesses {
                rows.push((stem.clone(), guess.name, guess.target.to_str().to_string()));
            }
        }
    }

    // Same-arch targets first, then by target, then by tool name.
    rows.sort_by(|a, b| {
        let same_arch = |target: &str| {
            !target.is_empty()
                && targets.iter().any(|local| {
                    Target::from_str(target).is_ok_and(|parsed| parsed.arch() == local.arch())
                })
        };
        same_arch(&b.2)
            .cmp(&same_arch(&a.2))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.1.cmp(&b.1))
    });

    println!();
    let stem_width = rows.iter().map(|row| row.0.len()).max().unwrap_or(6);
    let name_width = rows.iter().map(|row| row.1.len()).max().unwrap_or(4);
    let target_width = rows.iter().map(|row| row.2.len()).max().unwrap_or(6);
    println!(
        "  {:<stem_width$}  {:<name_width$}  {:<target_width$}",
        "ORIGINAL", "NAME", "TARGET",
    );
    println!(
        "  {:-<stem_width$}  {:-<name_width$}  {:-<target_width$}",
        "", "", "",
    );
    for row in &rows {
        let target = if row.2.is_empty() {
            "(unknown)"
        } else {
            &row.2
        };
        println!(
            "  {:<stem_width$}  {:<name_width$}  {:<target_width$}",
            row.0, row.1, target,
        );
    }
}

/// Whether `name` matches `stem` at a word boundary: `stem` starts with `name`
/// followed by `-`, `_`, `.` or the end of the string, so `qjs` does not match
/// `qjsc-linux-x86`.
fn name_boundary_match(stem: &str, name: &str) -> bool {
    stem == name
        || (stem.starts_with(name)
            && matches!(stem.as_bytes().get(name.len()), Some(b'-' | b'_' | b'.')))
}

/// The name a release asset is published under.
///
/// API download URLs (e.g. `…/artifacts/{id}/zip`) end in a path segment
/// without a dot, so the artifact's display name is used instead. Both
/// `--regex` and the install log must see the same value.
fn asset_filename(asset: &GhArtifact) -> String {
    let name = get_filename(&asset.browser_download_url);
    if name.contains('.') {
        name
    } else {
        asset.name.clone()
    }
}

/// Whether two ABIs are close enough to serve as a fallback when the exact ABI
/// is unavailable (msvc↔gnu on Windows, musl↔gnu on Linux).
pub(crate) fn is_compatible_abi(a: Option<Abi>, b: Option<Abi>) -> bool {
    matches!(
        (a, b),
        (Some(Abi::Msvc), Some(Abi::Gnu))
            | (Some(Abi::Gnu), Some(Abi::Msvc))
            | (Some(Abi::Musl), Some(Abi::Gnu))
            | (Some(Abi::Gnu), Some(Abi::Musl))
    )
}

/// Whether `asset` and `target` describe the same arch and OS with a
/// compatible ABI.
fn compatible_abi(asset: &Target, target: &Target) -> bool {
    asset.arch() == target.arch()
        && asset.os() == target.os()
        && is_compatible_abi(asset.abi(), target.abi())
}

/// Rank release assets against the requested targets, keeping the best
/// candidate per tool name.
fn rank_assets(artifacts: GhArtifacts, config: &InstallConfig) -> Result<Vec<Candidate>> {
    let targets = requested_targets(config)?;

    // `--regex` matches the original file name and must select exactly one
    // asset; it bypasses `guess_target` entirely.
    let regex = match &config.regex {
        Some(pattern) => {
            let regex = Regex::new(pattern).context("invalid --regex pattern")?;
            let matched: Vec<String> = artifacts
                .assets
                .iter()
                .filter(|asset| regex.is_match(&asset_filename(asset)))
                .map(|asset| asset.name.clone())
                .collect();
            if matched.is_empty() {
                bail!("--regex did not match any assets. Check the pattern and try again.");
            }
            if matched.len() > 1 {
                bail!(
                    "--regex matched {} assets, expected exactly 1. Pattern is too permissive.\n  Matched: {:#?}\n  Tighten the regex (e.g. anchor it to the platform triple) so only one asset remains.",
                    matched.len(),
                    matched
                );
            }
            Some(regex)
        }
        None => None,
    };

    // (penalized, rank, name, url)
    let mut candidates = Vec::new();

    for asset in artifacts.assets {
        let filename = asset_filename(&asset);

        if let Some(regex) = &regex {
            if regex.is_match(&filename) {
                candidates.push((
                    false,
                    u32::MAX,
                    name_no_ext(&filename),
                    filename.clone(),
                    asset.browser_download_url,
                ));
            }
            continue;
        }

        if is_skip(&asset.browser_download_url) {
            continue;
        }
        if ends_with_exe(&asset.browser_download_url)
            && targets.iter().any(|target| target.os() != Os::Windows)
        {
            continue;
        }

        let stem = name_no_ext(&filename);
        let guesses = guess_target(&stem);

        // `--name` matches the inferred tool name when available, and falls
        // back to a word-boundary match on the raw stem.
        if !config.name.is_empty() {
            let matched = if guesses.is_empty() {
                config
                    .name
                    .iter()
                    .any(|name| name_boundary_match(&stem, name))
            } else {
                config
                    .name
                    .iter()
                    .any(|name| guesses.iter().any(|guess| guess.name == name.as_str()))
            };
            if !matched {
                continue;
            }
        }

        // Exact target → compatible ABI → fuzzy arch+os. An explicit `--abi`
        // is strict: a different ABI is not a fallback for it.
        let mut penalized = false;
        let matched = if let Some(guess) = guesses.iter().find(|g| targets.contains(&g.target)) {
            Some(guess)
        } else if config.abi.is_none()
            && let Some(guess) = guesses.iter().find(|g| {
                targets
                    .iter()
                    .any(|target| compatible_abi(&g.target, target))
            })
        {
            penalized = true;
            Some(guess)
        } else if config.fuzzy {
            let guess = guesses.iter().find(|g| {
                targets
                    .iter()
                    .any(|target| g.target.arch() == target.arch() && g.target.os() == target.os())
            });
            penalized = guess.is_some();
            guess
        } else {
            None
        };

        // A single file with no platform in its name (an ISO, a shell script)
        // cannot be matched to a target. Install it only when the user asked
        // for it by name: silently preferring it over a platform binary would
        // be surprising.
        //
        // Archive assets must never take this path: a CI bundle such as
        // `ladybird-js-Linux-aarch64.zip` has no target this machine can use,
        // and downloading it anyway would ignore `--target` entirely.
        let Some(guess) = matched else {
            if !config.name.is_empty() && !is_archive_file(&filename) {
                candidates.push((
                    false,
                    0,
                    filename.clone(),
                    filename.clone(),
                    asset.browser_download_url.clone(),
                ));
            }
            continue;
        };

        // ARM platforms prefer musl: glibc builds often do not run there.
        let musl_bonus = match (guess.target.arch(), guess.target.abi()) {
            (Arch::Aarch64, Some(Abi::Musl)) => 10,
            _ => 0,
        };
        let rank = guess.rank + musl_bonus;
        let rank = if penalized {
            rank.saturating_sub(RANK_PENALTY)
        } else {
            rank
        };
        candidates.push((
            penalized,
            rank,
            guess.name.clone(),
            filename.clone(),
            asset.browser_download_url.clone(),
        ));
    }

    // With an explicit `--target`, an exact match must beat an ABI fallback:
    // `rank` measures how specifically the *file name* matched, not how well it
    // matches the requested target.
    let mut candidates: Vec<_> = if config.target.is_some() {
        let has_exact = candidates.iter().any(|(penalized, ..)| !*penalized);
        candidates
            .into_iter()
            .filter(|(penalized, ..)| !has_exact || !*penalized)
            .collect()
    } else {
        candidates
    };

    // `GhArtifacts::assets` is a `HashSet`, so its iteration order differs
    // between runs. Sort to make the choice reproducible: highest rank first,
    // then an archive over a bare binary (the archive can carry companion
    // files such as shared libraries), then the file name.
    candidates.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| is_archive_file(&b.3).cmp(&is_archive_file(&a.3)))
            .then_with(|| a.3.cmp(&b.3))
    });

    // Keep only the highest-ranked asset per tool name.
    // FIXME: variants such as `llrt-no-sdk` / `llrt-full-sdk` need user choice.
    let max_rank = candidates
        .iter()
        .map(|(_, rank, ..)| *rank)
        .max()
        .unwrap_or(0);
    let mut seen = Vec::new();
    let mut list = Vec::new();
    for (_, rank, name, file, url) in candidates {
        if rank < max_rank || seen.contains(&name) {
            continue;
        }
        seen.push(name.clone());
        list.push((name, file, to_proxy_url(&url, config.proxy)));
    }
    Ok(list)
}

/// Keep only the artifacts matching `--alias`.
///
/// The rename itself happens in [`crate::tree`]; this only narrows the
/// selection when an alias names one of several artifacts.
fn filter_alias(artifacts: Vec<Candidate>, config: &InstallConfig) -> Vec<Candidate> {
    match &config.alias {
        Some(alias) => {
            let matching: Vec<_> = artifacts
                .iter()
                .filter(|(name, ..)| name == alias)
                .cloned()
                .collect();
            if matching.is_empty() {
                artifacts
            } else {
                matching
            }
        }
        None => artifacts,
    }
}

/// Whether a manifest entry is an installable bundle for one of `targets`'
/// operating systems.
fn manifest_eligible(key: &str, artifact: &ManifestArtifact, targets: &[Target]) -> bool {
    if is_skip(&get_filename(key)) {
        return false;
    }
    if ends_with_exe(key) && targets.iter().any(|target| target.os() != Os::Windows) {
        return false;
    }
    // Only executable bundles are installable; other kinds (e.g. sources) are
    // deliberately ignored.
    match &artifact.kind {
        Some(kind) => kind == "executable-zip",
        None => true,
    }
}

/// Tool name derived from a release file name: the archive/platform suffix is
/// stripped and the leading tool name kept (`cargo-dist-x86_64-pc-windows-msvc.zip`
/// → `cargo-dist`).
///
/// A `name` that is already a bare tool name (`ant`) is returned unchanged.
fn tool_name(file_name: &str) -> String {
    let stem = name_no_ext(&get_filename(file_name));
    match guess_target(&stem).pop() {
        Some(guess) if !guess.name.is_empty() => guess.name,
        _ => stem,
    }
}

/// `(name, url)` of a matched manifest artifact.
fn manifest_candidate(url: &str, key: &str, artifact: &ManifestArtifact) -> Candidate {
    // `name` is the tool name for some manifests (`"ant"`) but the artifact
    // file name for cargo-dist's own schema
    // (`"cargo-dist-x86_64-pc-windows-msvc.zip"`), so normalize both.
    let name = match &artifact.name {
        Some(name) if !name.is_empty() => tool_name(name),
        _ => tool_name(key),
    };
    let file = get_filename(key);
    let url = if github_proxy::fetch::Url::is_valid(key) {
        key.to_string()
    } else {
        replace_filename(url, key)
    };
    (name, file, url)
}

static RE_RELEASE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^https://github\.com/(?P<owner>[^/]+)/(?P<repo>[^/]+)/releases/download/(?P<tag>[^/]+)/(?P<filename>.+)$",
    )
    .unwrap()
});

/// Route a release asset URL through the configured GitHub proxy.
fn to_proxy_url(url: &str, proxy: Proxy) -> String {
    if proxy == Proxy::Github {
        return url.to_string();
    }
    let Some(captures) = RE_RELEASE.captures(url) else {
        return url.to_string();
    };
    let release = Resource::Release {
        owner: captures["owner"].to_string(),
        repo: captures["repo"].to_string(),
        tag: captures["tag"].to_string(),
        name: captures["filename"].to_string(),
    };
    proxy.url(&release).unwrap_or_else(|| url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::DistManifest;
    use github_proxy::artifacts::GhArtifact;

    #[test]
    fn test_name_boundary_match() {
        assert!(name_boundary_match("qjs", "qjs"));
        assert!(name_boundary_match("qjs-linux-x86", "qjs"));
        assert!(name_boundary_match("qjs_linux-x86", "qjs"));
        assert!(name_boundary_match("qjs.linux-x86", "qjs"));
        assert!(!name_boundary_match("qjsc-linux-x86", "qjs"));
        assert!(!name_boundary_match("qjsc", "qjs"));
        assert!(!name_boundary_match("qjs", "qjsc"));
    }

    #[test]
    fn test_is_compatible_abi() {
        assert!(is_compatible_abi(Some(Abi::Msvc), Some(Abi::Gnu)));
        assert!(is_compatible_abi(Some(Abi::Gnu), Some(Abi::Msvc)));
        assert!(is_compatible_abi(Some(Abi::Musl), Some(Abi::Gnu)));
        assert!(is_compatible_abi(Some(Abi::Gnu), Some(Abi::Musl)));
        assert!(!is_compatible_abi(Some(Abi::Msvc), Some(Abi::Musl)));
        assert!(!is_compatible_abi(Some(Abi::Musl), Some(Abi::Msvc)));
        assert!(!is_compatible_abi(Some(Abi::Gnu), Some(Abi::Gnu)));
        assert!(!is_compatible_abi(Some(Abi::Msvc), Some(Abi::Msvc)));
        assert!(!is_compatible_abi(None, Some(Abi::Gnu)));
        assert!(!is_compatible_abi(Some(Abi::Gnu), None));
    }

    /// With an explicit `--target`, an exact target match must win over an ABI
    /// fallback. Regression: requesting `x86_64-unknown-linux-gnu` must select
    /// `lo-linux-x64.gz`, not the higher-ranked `lo-linux-musl-x64.gz`.
    #[test]
    fn test_target_exact_beats_abi_fallback() {
        let assets = ["lo-linux-x64.gz", "lo-linux-musl-x64.gz"]
            .into_iter()
            .map(|name| GhArtifact {
                name: name.to_string(),
                browser_download_url: format!(
                    "https://github.com/just-js/lo/releases/download/0.0.33-pre/{name}"
                ),
                size: 0,
                url: None,
            })
            .collect();

        let config = InstallConfig {
            target: Some(Target::from_str("x86_64-unknown-linux-gnu").unwrap()),
            ..Default::default()
        };
        let list = from_assets(GhArtifacts { assets }, &config).unwrap();
        assert_eq!(list.len(), 1, "expected exactly one artifact: {list:?}");
        assert!(
            list[0].url.ends_with("lo-linux-x64.gz"),
            "gnu target must select the gnu asset, got: {list:?}"
        );
    }

    /// Ventoy publishes platform installers plus a bare `sha256` file and a
    /// platform-independent live ISO. The checksum must never be a candidate,
    /// and the ISO is installable as one file once the user names it.
    #[test]
    fn test_named_single_file_without_target() {
        let assets: std::collections::HashSet<_> = [
            "ventoy-1.1.18-windows.zip",
            "ventoy-1.1.18-linux.tar.gz",
            "sha256",
            "ventoy-1.1.18-livecd.iso",
        ]
        .into_iter()
        .map(|name| GhArtifact {
            name: name.to_string(),
            browser_download_url: format!(
                "https://github.com/ventoy/Ventoy/releases/download/v1.1.18/{name}"
            ),
            size: 0,
            url: None,
        })
        .collect();

        let target = Some(Target::from_str("aarch64-apple-darwin").unwrap());

        // No platform binary and no explicit name: nothing is selected.
        let config = InstallConfig {
            target,
            ..Default::default()
        };
        let list = from_assets(
            GhArtifacts {
                assets: assets.clone(),
            },
            &config,
        )
        .unwrap();
        assert!(list.is_empty(), "{list:?}");

        // Naming the ISO explicitly installs it as a single file under its own
        // name instead of unpacking it.
        let config = InstallConfig {
            target,
            name: vec!["ventoy-1.1.18-livecd.iso".to_string()],
            ..Default::default()
        };
        let list = from_assets(GhArtifacts { assets }, &config).unwrap();
        assert_eq!(list.len(), 1, "{list:?}");
        assert_eq!(list[0].name, "ventoy-1.1.18-livecd.iso");
        assert_eq!(list[0].kind, Kind::Single);
        assert!(list[0].url.ends_with("ventoy-1.1.18-livecd.iso"));
    }

    /// `--abi` alone picks the ABI of the current platform, and an explicit
    /// ABI is strict: it never falls back to a compatible one.
    #[test]
    fn abi_filter_selects_the_requested_build() {
        let names = [
            "tool-x86_64-unknown-linux-gnu.tar.gz",
            "tool-x86_64-unknown-linux-musl.tar.gz",
            "tool-aarch64-unknown-linux-gnu.tar.gz",
            "tool-aarch64-unknown-linux-musl.tar.gz",
        ];
        let assets = || -> std::collections::HashSet<_> {
            names
                .into_iter()
                .map(|name| GhArtifact {
                    name: name.to_string(),
                    browser_download_url: format!(
                        "https://github.com/owner/tool/releases/download/v0.1.0/{name}"
                    ),
                    size: 0,
                    url: None,
                })
                .collect()
        };
        let base = Target::from_str("x86_64-unknown-linux-gnu").unwrap();

        let config = InstallConfig {
            target: Some(base),
            abi: Some(Abi::Musl),
            ..Default::default()
        };
        let list = from_assets(GhArtifacts { assets: assets() }, &config).unwrap();
        assert_eq!(list.len(), 1, "{list:?}");
        assert_eq!(list[0].file, "tool-x86_64-unknown-linux-musl.tar.gz");

        // Only a gnu build is published: asking for musl must not silently
        // install the compatible gnu build.
        let gnu_only: std::collections::HashSet<_> = ["tool-x86_64-unknown-linux-gnu.tar.gz"]
            .into_iter()
            .map(|name| GhArtifact {
                name: name.to_string(),
                browser_download_url: format!(
                    "https://github.com/owner/tool/releases/download/v0.1.0/{name}"
                ),
                size: 0,
                url: None,
            })
            .collect();
        let list = from_assets(GhArtifacts { assets: gnu_only }, &config).unwrap();
        assert!(list.is_empty(), "{list:?}");
    }

    /// `--os` / `--arch` / `--abi` can replace the whole triple.
    #[test]
    fn platform_component_filters_compose() {
        let names = [
            "tool-x86_64-unknown-linux-gnu.tar.gz",
            "tool-aarch64-unknown-linux-musl.tar.gz",
            "tool-x86_64-pc-windows-msvc.zip",
        ];
        let assets: std::collections::HashSet<_> = names
            .into_iter()
            .map(|name| GhArtifact {
                name: name.to_string(),
                browser_download_url: format!(
                    "https://github.com/owner/tool/releases/download/v0.1.0/{name}"
                ),
                size: 0,
                url: None,
            })
            .collect();
        let config = InstallConfig {
            target: Some(Target::from_str("x86_64-pc-windows-gnu").unwrap()),
            os: Some(Os::Linux),
            arch: Some(Arch::Aarch64),
            abi: Some(Abi::Musl),
            ..Default::default()
        };
        let list = from_assets(GhArtifacts { assets }, &config).unwrap();
        assert_eq!(list.len(), 1, "{list:?}");
        assert_eq!(list[0].file, "tool-aarch64-unknown-linux-musl.tar.gz");
    }

    /// Releases that publish both a bare binary and an archive for the same
    /// target must select the archive consistently. Regression: the asset set
    /// is a `HashSet`, so without a deterministic order the choice alternated
    /// between the bare binary and the archive across runs.
    #[test]
    fn archive_beats_bare_binary_deterministically() {
        let names = [
            "tool-v0.1.0-aarch64-unknown-linux-musl",
            "tool-v0.1.0-aarch64-unknown-linux-musl.tar.gz",
            "tool-v0.1.0-aarch64-unknown-linux-gnu",
            "tool-v0.1.0-aarch64-unknown-linux-gnu.tar.gz",
        ];
        let config = InstallConfig {
            target: Some(Target::from_str("aarch64-unknown-linux-gnu").unwrap()),
            ..Default::default()
        };

        for _ in 0..20 {
            let assets: std::collections::HashSet<_> = names
                .into_iter()
                .map(|name| GhArtifact {
                    name: name.to_string(),
                    browser_download_url: format!(
                        "https://github.com/owner/tool/releases/download/v0.1.0/{name}"
                    ),
                    size: 0,
                    url: None,
                })
                .collect();
            let list = from_assets(GhArtifacts { assets }, &config).unwrap();
            assert_eq!(list.len(), 1, "{list:?}");
            assert_eq!(
                list[0].file, "tool-v0.1.0-aarch64-unknown-linux-gnu.tar.gz",
                "{list:?}"
            );
        }
    }

    /// cargo-dist's own manifest names artifacts by file name
    /// (`cargo-dist-x86_64-pc-windows-msvc.zip`), which must not become the
    /// install directory name.
    #[test]
    fn test_manifest_name_is_normalized_to_tool_name() {
        for (input, expected) in [
            ("cargo-dist-x86_64-pc-windows-msvc.zip", "cargo-dist"),
            ("cargo-dist-aarch64-apple-darwin.tar.xz", "cargo-dist"),
            ("tool-v1.2.3-x86_64-unknown-linux-musl.tar.gz", "tool"),
            ("ant", "ant"),
            ("bare", "bare"),
        ] {
            assert_eq!(tool_name(input), expected, "{input}");
        }

        // The synthesized cargo-dist layout keeps the tool name for every
        // artifact, so the install directory is `cargo-dist`, not the zip name.
        let manifest: DistManifest = serde_json::from_str(
            r#"{
                "artifacts": {
                    "cargo-dist-x86_64-pc-windows-msvc.zip": {
                        "name": "cargo-dist-x86_64-pc-windows-msvc.zip",
                        "kind": "executable-zip",
                        "target_triples": ["x86_64-pc-windows-msvc"]
                    },
                    "cargo-dist-x86_64-pc-windows-msvc.zip.sha256": {
                        "name": "cargo-dist-x86_64-pc-windows-msvc.zip.sha256",
                        "kind": "checksum",
                        "target_triples": ["x86_64-pc-windows-msvc"]
                    }
                }
            }"#,
        )
        .unwrap();

        let config = InstallConfig {
            target: Some(Target::from_str("x86_64-pc-windows-msvc").unwrap()),
            ..Default::default()
        };
        let urls = from_manifest("dist-manifest.json", &manifest, &config).unwrap();
        assert_eq!(urls.len(), 1, "{urls:?}");
        assert_eq!(urls[0].name, "cargo-dist");
        assert!(
            urls[0]
                .url
                .ends_with("cargo-dist-x86_64-pc-windows-msvc.zip")
        );
    }

    /// CI artifacts are downloaded from `…/artifacts/{id}/zip`, whose last path
    /// segment has no extension. The published name must be used instead, so
    /// `--name` cannot smuggle a platform-less archive in through the
    /// single-file fallback (regression: `--name ladybird-js` downloaded three
    /// archives for foreign platforms).
    #[test]
    fn test_ci_artifact_uses_published_file_name() {
        let asset = GhArtifact {
            name: "ladybird-js-Linux-aarch64.zip".to_string(),
            browser_download_url:
                "https://api.github.com/repos/LadybirdBrowser/ladybird/actions/artifacts/1/zip"
                    .to_string(),
            size: 0,
            url: None,
        };
        assert_eq!(asset_filename(&asset), "ladybird-js-Linux-aarch64.zip");

        let assets: std::collections::HashSet<_> = [asset].into_iter().collect();
        let config = InstallConfig {
            name: vec!["ladybird-js".to_string()],
            target: Some(Target::from_str("x86_64-pc-windows-gnu").unwrap()),
            ..Default::default()
        };
        let list = from_assets(GhArtifacts { assets }, &config).unwrap();
        assert!(
            list.is_empty(),
            "a foreign-platform CI bundle must not be selected: {list:?}"
        );

        // For a matching platform the bundle is selected, and the install log
        // must show its published name rather than `zip`.
        let asset = GhArtifact {
            name: "ladybird-js-Linux-x86_64.zip".to_string(),
            browser_download_url:
                "https://api.github.com/repos/LadybirdBrowser/ladybird/actions/artifacts/2/zip"
                    .to_string(),
            size: 0,
            url: None,
        };
        let assets: std::collections::HashSet<_> = [asset].into_iter().collect();
        let config = InstallConfig {
            target: Some(Target::from_str("x86_64-unknown-linux-gnu").unwrap()),
            ..Default::default()
        };
        let list = from_assets(GhArtifacts { assets }, &config).unwrap();
        assert_eq!(list.len(), 1, "{list:?}");
        assert_eq!(list[0].file, "ladybird-js-Linux-x86_64.zip");
        assert_eq!(list[0].kind, Kind::Auto);
    }

    fn manifest(name: &str) -> DistManifest {
        let path = format!("{}/dist-manifest/{name}.json", env!("CARGO_MANIFEST_DIR"));
        let text = std::fs::read_to_string(path).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    /// The antjs manifest downloads bare binaries whose URL path ends in the
    /// platform name (e.g. `.../ant/windows-x64`) rather than the tool name.
    /// The installed binary name must come from the artifact's `name` field.
    #[test]
    fn test_antjs_manifest() {
        let manifest = manifest("ant");
        for (triple, suffix) in [
            ("x86_64-pc-windows-gnu", "/windows-x64"),
            ("x86_64-unknown-linux-gnu", "/linux-x64"),
            ("aarch64-unknown-linux-musl", "/linux-aarch64-musl"),
            ("aarch64-apple-darwin", "/darwin-aarch64"),
        ] {
            let config = InstallConfig {
                target: Some(Target::from_str(triple).unwrap()),
                ..Default::default()
            };
            let urls = from_manifest("manifest.json", &manifest, &config).unwrap();
            assert_eq!(
                urls.len(),
                1,
                "expected one artifact for {triple}: {urls:?}"
            );
            assert_eq!(urls[0].name, "ant", "binary name for {triple}");
            assert!(
                urls[0].url.ends_with(suffix),
                "url {} should end with {suffix}",
                urls[0].url
            );
        }
    }

    /// The bare manifest points at npm registry tarballs. The artifact URL
    /// filename is `bare-runtime-<platform>-<version>.tgz`, so the installed
    /// binary name must come from the artifact's `name` field (`"bare"`).
    #[test]
    fn test_bare_manifest() {
        let manifest = manifest("bare");
        for (triple, package) in [
            ("x86_64-pc-windows-msvc", "bare-runtime-win32-x64"),
            ("x86_64-unknown-linux-gnu", "bare-runtime-linux-x64"),
            ("aarch64-apple-darwin", "bare-runtime-darwin-arm64"),
            ("aarch64-linux-android", "bare-runtime-android-arm64"),
        ] {
            let config = InstallConfig {
                target: Some(Target::from_str(triple).unwrap()),
                ..Default::default()
            };
            let urls = from_manifest("manifest.json", &manifest, &config).unwrap();
            assert_eq!(
                urls.len(),
                1,
                "expected one artifact for {triple}: {urls:?}"
            );
            assert_eq!(urls[0].name, "bare", "binary name for {triple}");
            assert!(
                urls[0].url.contains(package),
                "url {} should contain {package}",
                urls[0].url
            );
        }
    }

    #[test]
    fn proxy_is_only_applied_to_release_assets() {
        let url = "https://github.com/o/r/releases/download/v1/tool.zip";
        assert_eq!(to_proxy_url(url, Proxy::Github), url);
        assert_eq!(
            to_proxy_url("https://example.com/tool.zip", Proxy::Github),
            "https://example.com/tool.zip"
        );
    }
}
