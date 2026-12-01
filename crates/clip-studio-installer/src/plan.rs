//! Pure install decisions shared by the setup engine and its tests.

use crate::bundle::Version;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    /// Perform (or repair) the installation.
    Proceed,
    /// Equal version in `--update` mode: nothing to do.
    NoOp,
    /// Installed version is newer than the package: refuse.
    Downgrade,
}

/// Downgrade protection and equal-version semantics.
///
/// * installed newer than package -> [`Decision::Downgrade`] (exit code 4)
/// * installed equal to package in `--update` mode -> [`Decision::NoOp`]
/// * otherwise -> [`Decision::Proceed`] (interactive equal-version = repair)
pub fn decide(installed: Option<Version>, package: Version, update: bool) -> Decision {
    let Some(installed) = installed else {
        return Decision::Proceed;
    };
    if installed > package {
        Decision::Downgrade
    } else if installed == package && update {
        Decision::NoOp
    } else {
        Decision::Proceed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(major: u64, minor: u64, patch: u64) -> Version {
        Version::new(major, minor, patch)
    }

    #[test]
    fn fresh_install_always_proceeds() {
        assert_eq!(decide(None, v(1, 0, 0), false), Decision::Proceed);
        assert_eq!(decide(None, v(1, 0, 0), true), Decision::Proceed);
    }

    #[test]
    fn newer_package_upgrades() {
        assert_eq!(
            decide(Some(v(0, 9, 0)), v(1, 0, 0), false),
            Decision::Proceed
        );
        assert_eq!(
            decide(Some(v(0, 9, 0)), v(1, 0, 0), true),
            Decision::Proceed
        );
    }

    #[test]
    fn equal_version_is_repair_interactively_and_noop_on_update() {
        assert_eq!(
            decide(Some(v(1, 0, 0)), v(1, 0, 0), false),
            Decision::Proceed
        );
        assert_eq!(decide(Some(v(1, 0, 0)), v(1, 0, 0), true), Decision::NoOp);
    }

    #[test]
    fn older_package_is_refused_in_every_mode() {
        assert_eq!(
            decide(Some(v(1, 1, 0)), v(1, 0, 0), false),
            Decision::Downgrade
        );
        assert_eq!(
            decide(Some(v(1, 1, 0)), v(1, 0, 0), true),
            Decision::Downgrade
        );
        // The C# v0.1.19 uninstall entry has no DisplayVersion and is treated
        // as 0.0.0, so the first Rust release is an upgrade rather than a
        // downgrade.
        assert_eq!(
            decide(Some(v(0, 0, 0)), v(1, 0, 0), true),
            Decision::Proceed
        );
    }
}
