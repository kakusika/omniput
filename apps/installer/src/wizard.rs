//! Linear wizard state machine and dynamic step-list logic.

use crate::msi::{FeatureSelection, InstallMode, InstalledState, MsiOperation};

/// Discrete screens of the installer wizard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepId {
    Welcome,
    Maintenance,
    Components,
    Confirm,
    Progress,
    Finish,
}

impl StepId {
    pub const fn as_page_id(self) -> &'static str {
        match self {
            Self::Welcome => "welcome",
            Self::Maintenance => "maintenance",
            Self::Components => "components",
            Self::Confirm => "confirm",
            Self::Progress => "progress",
            Self::Finish => "finish",
        }
    }
}

/// Action chosen on the Maintenance screen when the same package is installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MaintenanceChoice {
    #[default]
    Change,
    Repair,
    Uninstall,
}

impl MaintenanceChoice {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Change => "change",
            Self::Repair => "repair",
            Self::Uninstall => "uninstall",
        }
    }

    pub fn from_str_id(s: &str) -> Self {
        match s {
            "repair" => Self::Repair,
            "uninstall" => Self::Uninstall,
            _ => Self::Change,
        }
    }
}

/// Complete wizard navigation state.
#[derive(Debug, Clone)]
pub struct WizardState {
    pub mode: InstallMode,
    pub same_package: bool,
    pub maintenance: MaintenanceChoice,
    pub current: StepId,
}

impl WizardState {
    pub fn new(mode: InstallMode, same_package: bool) -> Self {
        let initial_step = if mode == InstallMode::SameVersion && same_package {
            StepId::Maintenance
        } else {
            StepId::Welcome
        };
        Self {
            mode,
            same_package,
            maintenance: MaintenanceChoice::Change,
            current: initial_step,
        }
    }

    /// Returns the ordered step list for the current mode and maintenance choice.
    /// Changing `maintenance` on Step 1 immediately updates the sidebar steps.
    pub fn steps(&self) -> Vec<StepId> {
        if self.mode == InstallMode::SameVersion && self.same_package {
            match self.maintenance {
                MaintenanceChoice::Change => vec![
                    StepId::Maintenance,
                    StepId::Components,
                    StepId::Confirm,
                    StepId::Progress,
                    StepId::Finish,
                ],
                MaintenanceChoice::Repair | MaintenanceChoice::Uninstall => vec![
                    StepId::Maintenance,
                    StepId::Confirm,
                    StepId::Progress,
                    StepId::Finish,
                ],
            }
        } else {
            vec![
                StepId::Welcome,
                StepId::Components,
                StepId::Confirm,
                StepId::Progress,
                StepId::Finish,
            ]
        }
    }

    /// Zero-based index of `self.current` inside `self.steps()`.
    pub fn current_index(&self) -> usize {
        self.steps()
            .iter()
            .position(|&s| s == self.current)
            .unwrap_or(0)
    }

    pub fn can_go_back(&self, finished_ok: bool) -> bool {
        match self.current {
            StepId::Welcome | StepId::Maintenance | StepId::Progress => false,
            StepId::Components | StepId::Confirm => true,
            StepId::Finish => !finished_ok,
        }
    }

    /// Advances to the next step before `Progress`. Returns `true` if the next
    /// step is `Progress` (caller should start the MSI worker).
    pub fn advance(&mut self) -> bool {
        let steps = self.steps();
        let idx = self.current_index();
        if let Some(&next) = steps.get(idx + 1) {
            self.current = next;
            return next == StepId::Progress;
        }
        false
    }

    /// Moves one step backward (from `Finish` on error, returns to `Confirm`).
    pub fn go_back(&mut self, finished_ok: bool) {
        if !self.can_go_back(finished_ok) {
            return;
        }
        if self.current == StepId::Finish {
            self.current = StepId::Confirm;
            return;
        }
        let steps = self.steps();
        let idx = self.current_index();
        if idx > 0 {
            self.current = steps[idx - 1];
        }
    }

    pub fn is_uninstall(&self) -> bool {
        self.mode == InstallMode::SameVersion
            && self.same_package
            && self.maintenance == MaintenanceChoice::Uninstall
    }

    pub fn is_change_flow(&self) -> bool {
        self.mode == InstallMode::SameVersion
            && self.same_package
            && self.maintenance == MaintenanceChoice::Change
    }

    /// Builds the `MsiOperation` corresponding to the current wizard path.
    pub fn to_operation(
        &self,
        selection: FeatureSelection,
        installed: Option<&InstalledState>,
    ) -> MsiOperation {
        if self.mode == InstallMode::SameVersion && self.same_package {
            match self.maintenance {
                MaintenanceChoice::Change => {
                    let prev = installed.map(|s| s.features).unwrap_or_default();
                    if prev == selection {
                        MsiOperation::Repair
                    } else {
                        MsiOperation::Modify {
                            features: selection,
                            previous: prev,
                        }
                    }
                }
                MaintenanceChoice::Repair => MsiOperation::Repair,
                MaintenanceChoice::Uninstall => MsiOperation::Uninstall {
                    product_code: installed.and_then(|s| s.product_code.clone()),
                },
            }
        } else {
            MsiOperation::InstallOrUpgrade {
                features: selection,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_install_walks_five_linear_steps() {
        let mut w = WizardState::new(InstallMode::FreshInstall, false);
        assert_eq!(w.current, StepId::Welcome);
        assert_eq!(
            w.steps(),
            vec![
                StepId::Welcome,
                StepId::Components,
                StepId::Confirm,
                StepId::Progress,
                StepId::Finish
            ]
        );
        assert!(!w.can_go_back(false));

        assert!(!w.advance());
        assert_eq!(w.current, StepId::Components);
        assert!(w.can_go_back(false));

        assert!(!w.advance());
        assert_eq!(w.current, StepId::Confirm);

        assert!(w.advance());
        assert_eq!(w.current, StepId::Progress);
        assert!(!w.can_go_back(false));
    }

    #[test]
    fn maintenance_sidebar_changes_dynamically_with_choice() {
        let mut w = WizardState::new(InstallMode::SameVersion, true);
        assert_eq!(w.current, StepId::Maintenance);

        w.maintenance = MaintenanceChoice::Change;
        assert_eq!(w.steps().len(), 5);
        assert!(w.steps().contains(&StepId::Components));

        w.maintenance = MaintenanceChoice::Repair;
        assert_eq!(w.steps().len(), 4);
        assert!(!w.steps().contains(&StepId::Components));

        w.maintenance = MaintenanceChoice::Uninstall;
        assert_eq!(w.steps().len(), 4);
        assert!(w.is_uninstall());

        // Advancing from Maintenance -> Confirm directly for Uninstall.
        assert!(!w.advance());
        assert_eq!(w.current, StepId::Confirm);
        w.go_back(false);
        assert_eq!(w.current, StepId::Maintenance);
    }

    #[test]
    fn error_on_finish_allows_back_to_confirm_while_success_does_not() {
        let mut w = WizardState::new(InstallMode::FreshInstall, false);
        w.current = StepId::Finish;
        assert!(!w.can_go_back(true));
        assert!(w.can_go_back(false));

        w.go_back(false);
        assert_eq!(w.current, StepId::Confirm);
    }
}
