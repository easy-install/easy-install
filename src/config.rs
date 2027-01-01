use crate::error::{Context, Result};
use crate::remote::RemoteConfig;
use github_proxy::Proxy;
use guess_target::{Abi, Arch, IntoEnumIterator, Os, Target, Vendor};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use which_shell::Shell;

/// Everything one install needs: where to install, what to select, and how to
/// fetch it.
///
/// This is the resolved form of the CLI arguments, with the persistent
/// configuration file already merged in.
#[derive(Debug, Clone)]
pub struct InstallConfig {
    pub dir: Option<String>,
    pub name: Vec<String>,
    pub alias: Option<String>,
    pub target: Option<Target>,
    /// Platform filters that refine the target when `--target` is not given.
    ///
    /// Each component is `None` (no restriction); unset components keep the
    /// base platform's value and an unset ABI falls back to a compatible one.
    pub os: Option<Os>,
    pub arch: Option<Arch>,
    pub vendor: Option<Vendor>,
    pub abi: Option<Abi>,
    pub retry: usize,
    pub proxy: Proxy,
    pub timeout: u64,
    pub strip: bool,
    pub upx: bool,
    pub quiet: bool,
    /// Whether adding the install directory to `PATH` is skipped.
    pub skip_path: bool,
    /// Shell whose configuration receives the install directory.
    ///
    /// `None` lets a local install detect the current shell; a remote install
    /// falls back to [`Shell::Bash`].
    pub shell: Option<Shell>,
    pub fuzzy: bool,
    pub regex: Option<String>,
    /// When set, install to this SSH host instead of the local filesystem.
    pub remote: Option<RemoteConfig>,
}

impl Default for InstallConfig {
    fn default() -> Self {
        Self {
            dir: None,
            name: Vec::new(),
            alias: None,
            target: None,
            os: None,
            arch: None,
            vendor: None,
            abi: None,
            retry: 3,
            proxy: Proxy::Github,
            timeout: 600,
            strip: false,
            upx: false,
            quiet: false,
            skip_path: false,
            shell: None,
            fuzzy: false,
            regex: None,
            remote: None,
        }
    }
}

impl InstallConfig {
    /// Load configuration from the persistent config file, falling back to
    /// defaults for everything it does not set.
    pub fn load() -> Self {
        let persistent = PersistentConfig::load();

        Self {
            dir: persistent.dir,
            name: Vec::new(),
            alias: None,
            target: persistent.target,
            os: None,
            arch: None,
            vendor: None,
            abi: None,
            retry: persistent.retry.unwrap_or(3) as usize,
            proxy: persistent.proxy.unwrap_or(Proxy::Github),
            timeout: persistent.timeout.unwrap_or(600),
            strip: persistent.strip.unwrap_or(false),
            upx: persistent.upx.unwrap_or(false),
            quiet: false,
            skip_path: false,
            shell: None,
            fuzzy: false,
            regex: None,
            remote: None,
        }
    }

    /// Target triples to match artifacts against.
    ///
    /// An explicit [`Self::target`] wins; otherwise the compile-time target of
    /// this binary. Remote installs fill [`Self::target`] with the probed
    /// remote platform before matching.
    ///
    /// When any of [`Self::os`], [`Self::arch`], [`Self::vendor`] and
    /// [`Self::abi`] is set, the base platform is narrowed component-wise:
    /// unset components keep the base value, and an unset ABI prefers the base
    /// ABI (or one compatible with it) when the filtered set has one.
    pub fn targets(&self) -> Vec<Target> {
        let base = match self.target {
            Some(target) => vec![target],
            None => guess_target::get_local_target().to_vec(),
        };
        if !self.has_platform_filter() {
            return base;
        }

        let mut targets: Vec<Target> = base
            .iter()
            .flat_map(|base| self.filter_targets(*base))
            .collect();
        targets.sort_by_key(|target| target.to_str());
        targets.dedup();
        targets
    }

    /// Whether `--os` / `--arch` / `--vendor` / `--abi` narrow the platform.
    pub fn has_platform_filter(&self) -> bool {
        self.os.is_some() || self.arch.is_some() || self.vendor.is_some() || self.abi.is_some()
    }

    /// The targets inside `base`'s arch/OS that match the component filters.
    fn filter_targets(&self, base: Target) -> Vec<Target> {
        let arch = self.arch.unwrap_or_else(|| base.arch());
        let os = self.os.unwrap_or_else(|| base.os());

        let candidates: Vec<Target> = Target::iter()
            .filter(|target| target.arch() == arch && target.os() == os)
            .filter(|target| self.vendor.is_none_or(|vendor| target.vender() == vendor))
            .collect();

        match self.abi {
            Some(abi) => candidates
                .into_iter()
                .filter(|target| target.abi() == Some(abi))
                .collect(),
            None => {
                // Prefer the base ABI, then a compatible one, so `--os linux`
                // on a gnu host picks the gnu build instead of an arbitrary
                // ABI; if neither is available, leave the ABI open.
                if candidates.iter().any(|target| target.abi() == base.abi()) {
                    return candidates
                        .into_iter()
                        .filter(|target| target.abi() == base.abi())
                        .collect();
                }
                let compatible: Vec<Target> = candidates
                    .iter()
                    .copied()
                    .filter(|target| crate::select::is_compatible_abi(target.abi(), base.abi()))
                    .collect();
                if compatible.is_empty() {
                    candidates
                } else {
                    compatible
                }
            }
        }
    }

    /// Description of the component filters, for messages when no target
    /// triple matches them.
    pub fn describe_platform_filter(&self) -> String {
        let mut parts = Vec::new();
        if let Some(os) = self.os {
            parts.push(format!("os={os}"));
        }
        if let Some(arch) = self.arch {
            parts.push(format!("arch={arch}"));
        }
        if let Some(vendor) = self.vendor {
            parts.push(format!("vendor={vendor}"));
        }
        if let Some(abi) = self.abi {
            parts.push(format!("abi={abi}"));
        }
        parts.join(", ")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PersistentConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy: Option<Proxy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<Target>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upx: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strip: Option<bool>,
}

pub const DEFAULT_CONFIG_NAME: &str = "ei_config.json";
pub const DEFAULT_CONFIG_DIR: &str = ".ei";

fn get_config_path() -> Result<PathBuf> {
    let exe_path = std::env::current_exe().context("Failed to get executable path")?;
    let exe_dir = exe_path
        .parent()
        .context("Failed to get executable directory")?;
    Ok(exe_dir.join(DEFAULT_CONFIG_NAME))
}

fn get_default_config_path() -> Result<PathBuf> {
    let mut home = dirs::home_dir().context("Failed to get home dir")?;
    home.push(DEFAULT_CONFIG_DIR);
    home.push(DEFAULT_CONFIG_NAME);
    Ok(home)
}

fn read_config(config_path: &PathBuf) -> Result<PersistentConfig> {
    let content = std::fs::read_to_string(config_path)?;
    let c = serde_json::from_str::<PersistentConfig>(&content)?;
    Ok(c)
}

impl PersistentConfig {
    pub fn load() -> Self {
        for get_path in [get_config_path, get_default_config_path] {
            if let Ok(config_path) = get_path()
                && config_path.exists()
                && let Ok(c) = read_config(&config_path)
            {
                return c;
            };
        }

        let default_config = Self::default();
        let _ = default_config.save_quiet(true);
        default_config
    }

    pub fn save_quiet(&self, quiet: bool) -> Result<()> {
        let config_path = get_config_path()?;
        let content =
            serde_json::to_string_pretty(self).context("Failed to serialize configuration")?;
        std::fs::write(&config_path, content).context("Failed to write configuration file")?;
        if !quiet {
            println!("Configuration saved to: {}", config_path.display());
        }
        Ok(())
    }
}

/// Edits driven by `ei config`; embedders build [`PersistentConfig`] directly.
#[cfg(feature = "cli")]
impl PersistentConfig {
    pub fn set_proxy(&mut self, proxy: Proxy) {
        self.proxy = Some(proxy);
    }

    pub fn set_dir(&mut self, dir: String) {
        self.dir = Some(dir);
    }

    pub fn set_target(&mut self, target: Target) {
        self.target = Some(target);
    }

    pub fn set_timeout(&mut self, timeout: u64) {
        self.timeout = Some(timeout);
    }
    pub fn set_retry(&mut self, retry: u64) {
        self.retry = Some(retry);
    }
    pub fn set_upx(&mut self, upx: bool) {
        self.upx = Some(upx);
    }
    pub fn set_strip(&mut self, strip: bool) {
        self.strip = Some(strip);
    }
    pub fn display(&self) {
        println!("{}", serde_json::to_string_pretty(self).unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(target: Target) -> InstallConfig {
        InstallConfig {
            target: Some(target),
            ..Default::default()
        }
    }

    #[test]
    fn without_filters_the_target_is_unchanged() {
        let config = base(Target::X86_64UnknownLinuxGnu);
        assert!(!config.has_platform_filter());
        assert_eq!(config.targets(), vec![Target::X86_64UnknownLinuxGnu]);
    }

    /// `--abi` swaps the ABI of the base platform instead of requiring the
    /// whole triple.
    #[test]
    fn abi_filter_refines_the_base_target() {
        let musl = InstallConfig {
            abi: Some(Abi::Musl),
            ..base(Target::X86_64UnknownLinuxGnu)
        };
        assert_eq!(musl.targets(), vec![Target::X86_64UnknownLinuxMusl]);

        let gnu = InstallConfig {
            abi: Some(Abi::Gnu),
            ..base(Target::X86_64UnknownLinuxMusl)
        };
        assert_eq!(gnu.targets(), vec![Target::X86_64UnknownLinuxGnu]);
    }

    /// Components compose; unset ones follow the base target, and a base ABI
    /// that no longer applies is replaced by a compatible one.
    #[test]
    fn os_arch_vendor_and_abi_compose() {
        let linux_arm = InstallConfig {
            os: Some(Os::Linux),
            arch: Some(Arch::Aarch64),
            ..base(Target::X86_64PcWindowsGnu)
        };
        assert_eq!(linux_arm.targets(), vec![Target::Aarch64UnknownLinuxGnu]);

        let linux_arm_musl = InstallConfig {
            abi: Some(Abi::Musl),
            ..linux_arm
        };
        assert_eq!(
            linux_arm_musl.targets(),
            vec![Target::Aarch64UnknownLinuxMusl]
        );

        // Windows has no aarch64-gnu triple: the msvc build is compatible with
        // the gnu base and is chosen instead.
        let windows_arm = InstallConfig {
            arch: Some(Arch::Aarch64),
            ..base(Target::X86_64PcWindowsGnu)
        };
        assert_eq!(windows_arm.targets(), vec![Target::Aarch64PcWindowsMsvc]);

        let darwin = InstallConfig {
            os: Some(Os::Darwin),
            arch: Some(Arch::Aarch64),
            vendor: Some(Vendor::Apple),
            ..base(Target::X86_64UnknownLinuxGnu)
        };
        assert_eq!(darwin.targets(), vec![Target::Aarch64AppleDarwin]);
    }

    /// A combination that names no known target yields no match, and the
    /// description names the pieces the user asked for.
    #[test]
    fn impossible_combination_matches_nothing() {
        let config = InstallConfig {
            os: Some(Os::Darwin),
            abi: Some(Abi::Gnu),
            ..base(Target::X86_64UnknownLinuxGnu)
        };
        assert!(config.targets().is_empty());
        assert_eq!(config.describe_platform_filter(), "os=darwin, abi=gnu");
    }
}
