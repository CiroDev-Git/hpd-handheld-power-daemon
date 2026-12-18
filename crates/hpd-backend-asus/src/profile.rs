// SPDX-License-Identifier: GPL-3.0-or-later

use hpd_capabilities::platform_profile::PlatformProfile;
use hpd_capabilities::profile::ProfileName;
use hpd_error::HpdError;
use hpd_sysfs::SysfsIo;

/// Legacy single-handler ACPI interface. Still the only one on older
/// kernels; on newer ones it is a compatibility alias that reports
/// `custom` when several handlers disagree.
const LEGACY_PROFILE_PATH: &str = "/sys/firmware/acpi/platform_profile";
const LEGACY_CHOICES_PATH: &str = "/sys/firmware/acpi/platform_profile_choices";

/// Per-handler class interface (`platform-profile-N/{name,profile,choices}`),
/// available on kernels >= 6.14. Addressing the `asus-wmi` handler directly
/// avoids the aggregated legacy node, which reads `custom` (and rejects
/// writes) as soon as another handler (e.g. `amd-pmf`) is registered.
const CLASS_DIR: &str = "/sys/class/platform-profile";
const ASUS_HANDLER_NAME: &str = "asus-wmi";

/// The kernel's marker for "handlers disagree / no single profile". It is
/// readable but never a valid value to write back.
const ACPI_CUSTOM: &str = "custom";

const ACPI_QUIET: &str = "quiet";
const ACPI_LOW_POWER: &str = "low-power";
const ACPI_BALANCED: &str = "balanced";
const ACPI_PERFORMANCE: &str = "performance";

/// [`PlatformProfile`] implementation for ASUS handhelds.
///
/// Reads/writes `/sys/firmware/acpi/platform_profile` and translates
/// between the kernel's vendor-specific strings (`quiet`,
/// `low-power`, `balanced`, `performance`, …) and the domain
/// [`ProfileName`] enum. Honours `platform_profile_choices` when
/// resolving `PowerSaver` to the option the firmware actually advertises.
pub struct AsusProfileBackend<S: SysfsIo> {
    sysfs: S,
}

impl<S: SysfsIo> AsusProfileBackend<S> {
    /// Wrap a `SysfsIo` handle (see [`AsusBackend::new`](crate::AsusBackend::new)).
    pub fn new(sysfs: S) -> Self {
        Self { sysfs }
    }

    /// `(profile_path, choices_path)` — the `asus-wmi` class handler when
    /// the kernel exposes one, else the legacy ACPI files.
    fn paths(&self) -> (String, String) {
        let mut handlers = self.sysfs.read_dir_names(CLASS_DIR);
        handlers.sort_unstable();
        for entry in handlers {
            let base = format!("{CLASS_DIR}/{entry}");
            let is_asus = self
                .sysfs
                .read_string(format!("{base}/name"))
                .map(|n| n.trim() == ASUS_HANDLER_NAME)
                .unwrap_or(false);
            if is_asus {
                return (format!("{base}/profile"), format!("{base}/choices"));
            }
        }
        (
            LEGACY_PROFILE_PATH.to_string(),
            LEGACY_CHOICES_PATH.to_string(),
        )
    }

    /// Read the `choices` file and return the real options exposed by the kernel.
    fn get_available_choices(&self, choices_path: &str) -> Result<Vec<String>, HpdError> {
        let val_str = self.sysfs.read_string(choices_path)?;
        Ok(val_str.split_whitespace().map(|s| s.to_string()).collect())
    }

    /// Parser from kernel to abstract domain
    fn parse_profile(val: &str) -> ProfileName {
        match val {
            ACPI_LOW_POWER | ACPI_QUIET => ProfileName::PowerSaver,
            ACPI_BALANCED => ProfileName::Balanced,
            ACPI_PERFORMANCE => ProfileName::Performance,
            other => ProfileName::Custom(other.to_string()),
        }
    }

    /// Map our abstract domain to a kernel-supported string, using the available options.
    fn resolve_target_string(&self, profile: &ProfileName, choices: &[String]) -> String {
        match profile {
            ProfileName::PowerSaver => {
                if choices.contains(&ACPI_QUIET.to_string()) {
                    ACPI_QUIET.to_string()
                } else if choices.contains(&ACPI_LOW_POWER.to_string()) {
                    ACPI_LOW_POWER.to_string()
                } else {
                    ACPI_BALANCED.to_string() // Safe fallback
                }
            }
            ProfileName::Balanced => ACPI_BALANCED.to_string(), // Universal on x86
            ProfileName::Performance => ACPI_PERFORMANCE.to_string(),
            ProfileName::Custom(c) => c.clone(),
        }
    }
}

impl<S: SysfsIo> PlatformProfile for AsusProfileBackend<S> {
    fn get_active_profile(&self) -> Result<ProfileName, HpdError> {
        let (profile_path, _) = self.paths();
        let val_str = self.sysfs.read_string(profile_path)?;
        Ok(Self::parse_profile(val_str.trim()))
    }

    fn set_active_profile(&self, profile: &ProfileName) -> Result<(), HpdError> {
        let (profile_path, choices_path) = self.paths();
        let choices = self.get_available_choices(&choices_path)?;
        let target_str = self.resolve_target_string(profile, &choices);
        if target_str.eq_ignore_ascii_case(ACPI_CUSTOM) {
            // `custom` is a read-only marker ("handlers disagree"); the
            // kernel rejects it with EINVAL. There is no profile to
            // restore, so leave the hardware as is.
            tracing::warn!("platform_profile reads `custom`; not writing it back");
            return Ok(());
        }
        self.sysfs.write_string(profile_path, &target_str)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use hpd_sysfs::MockSysfs;

    fn legacy(mock: &MockSysfs, value: &str) {
        mock.create_file("sys/firmware/acpi/platform_profile", value);
        mock.create_file(
            "sys/firmware/acpi/platform_profile_choices",
            "quiet balanced performance",
        );
    }

    fn handler(mock: &MockSysfs, n: u8, name: &str, value: &str) {
        let base = format!("sys/class/platform-profile/platform-profile-{n}");
        mock.create_file(format!("{base}/name"), name);
        mock.create_file(format!("{base}/profile"), value);
        mock.create_file(format!("{base}/choices"), "low-power balanced performance");
    }

    #[test]
    fn legacy_layout_reads_and_writes_unchanged() {
        let mock = MockSysfs::new();
        legacy(&mock, "balanced");
        let backend = AsusProfileBackend::new(mock.clone());
        assert_eq!(backend.get_active_profile().unwrap(), ProfileName::Balanced);

        backend
            .set_active_profile(&ProfileName::PowerSaver)
            .unwrap();
        assert_eq!(
            mock.read_string("/sys/firmware/acpi/platform_profile")
                .unwrap(),
            "quiet"
        );
    }

    #[test]
    fn prefers_the_asus_wmi_class_handler_over_the_legacy_node() {
        let mock = MockSysfs::new();
        // The aggregated legacy node says `custom` because amd-pmf and
        // asus-wmi disagree; the per-handler files are authoritative.
        legacy(&mock, "custom");
        handler(&mock, 0, "amd-pmf", "performance");
        handler(&mock, 1, "asus-wmi", "balanced");
        let backend = AsusProfileBackend::new(mock.clone());

        assert_eq!(backend.get_active_profile().unwrap(), ProfileName::Balanced);

        backend
            .set_active_profile(&ProfileName::PowerSaver)
            .unwrap();
        assert_eq!(
            mock.read_string("/sys/class/platform-profile/platform-profile-1/profile")
                .unwrap(),
            "low-power"
        );
        // Neither the other handler nor the legacy node were touched.
        assert_eq!(
            mock.read_string("/sys/class/platform-profile/platform-profile-0/profile")
                .unwrap(),
            "performance"
        );
        assert_eq!(
            mock.read_string("/sys/firmware/acpi/platform_profile")
                .unwrap(),
            "custom"
        );
    }

    #[test]
    fn falls_back_to_legacy_when_no_asus_wmi_handler_exists() {
        let mock = MockSysfs::new();
        legacy(&mock, "performance");
        handler(&mock, 0, "amd-pmf", "balanced");
        let backend = AsusProfileBackend::new(mock.clone());
        assert_eq!(
            backend.get_active_profile().unwrap(),
            ProfileName::Performance
        );
    }

    #[test]
    fn never_writes_custom_back_to_the_kernel() {
        let mock = MockSysfs::new();
        legacy(&mock, "balanced");
        let backend = AsusProfileBackend::new(mock.clone());
        backend
            .set_active_profile(&ProfileName::Custom("custom".into()))
            .unwrap();
        assert_eq!(
            mock.read_string("/sys/firmware/acpi/platform_profile")
                .unwrap(),
            "balanced",
            "`custom` must never reach platform_profile"
        );
    }
}
