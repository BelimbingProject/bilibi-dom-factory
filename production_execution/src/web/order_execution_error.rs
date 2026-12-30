//! Map completion refusals to fields in the execution dialog.
use super::{order_execution::ExecutionDraft, order_shared::push_error};
use bilibi_factory_inventory::{Item, Location, Material};

impl ExecutionDraft {
    // PageContracts returns field messages. Inventory numbers the submitted
    // draws, so map past any untouched extra rows in the visible draft.
    fn shortage(
        &self,
        message: &str,
        items: &[Item],
        locations: &[Location],
        materials: &[Material],
    ) -> Option<(usize, String)> {
        let (number, reason) = message
            .strip_prefix("Input ")?
            .split_once(": Insufficient ")?;
        let index = number.parse::<usize>().ok()?.checked_sub(1)?;
        let (row, line) = self
            .inputs
            .iter()
            .enumerate()
            .filter(|(_, l)| !l.item_id.trim().is_empty())
            .nth(index)?;
        let id = line.item_id.parse::<i64>().ok()?;
        let place = line.location_id.parse::<i64>().ok()?;
        let item = items
            .iter()
            .find(|i| i.id == id)
            .map(|i| format!("{} ({})", i.title, i.sku))
            .unwrap_or_else(|| format!("Item #{id}"));
        let location = locations
            .iter()
            .find(|l| l.id == place)
            .map(|l| format!("{} ({})", l.name, l.code))
            .unwrap_or_else(|| format!("Location #{place}"));
        let unit = &materials.iter().find(|m| m.item_id == id)?.native_unit.code;
        Some((
            row,
            format!(
                "Input {} · {item} at {location} ({unit}). Insufficient {reason}",
                row + 1
            ),
        ))
    }

    pub(super) fn apply_submit_error(
        &mut self,
        message: &str,
        can_override: bool,
        items: &[Item],
        locations: &[Location],
        materials: &[Material],
    ) -> String {
        if let Some((row, human)) = self.shortage(message, items, locations, materials) {
            push_error(
                &mut self.summary,
                &mut self.errors,
                &format!("exec-in-{row}-qty"),
                &human,
            );
            return human;
        }
        let lower = message.to_lowercase();
        if message.starts_with("No variance") {
            let human = "Quantities already balance, so no variance is needed. Clear the variance fields and try again.".to_owned();
            self.summary.push("exec-variance-evidence", &human);
            self.errors
                .entry("exec-variance-evidence".into())
                .or_default()
                .push("Clear variance evidence when quantities already balance.".into());
            if !self.variance_basis.trim().is_empty() {
                self.errors
                    .entry("exec-variance-basis".into())
                    .or_default()
                    .push("Clear the variance reason when quantities already balance.".into());
            }
            return human;
        }
        if message.contains("Variance required") || lower.contains("variance") {
            let human = "Input and output quantities differ. Enter variance evidence and a variance reason below.".to_owned();
            self.summary.push("exec-variance-evidence", &human);
            let missing_ev = self.variance_evidence.trim().is_empty();
            let missing_basis = self.variance_basis.trim().is_empty();
            if missing_ev {
                self.errors
                    .entry("exec-variance-evidence".into())
                    .or_default()
                    .push("Enter variance evidence for the quantity difference.".into());
            }
            if missing_basis {
                self.errors
                    .entry("exec-variance-basis".into())
                    .or_default()
                    .push("Enter a variance reason.".into());
            }
            if !missing_ev && !missing_basis {
                self.errors
                    .entry("exec-variance-evidence".into())
                    .or_default()
                    .push(human.clone());
            }
            return human;
        }
        if message.contains("Material held")
            || lower.contains("hold override")
            || lower.contains("override refused")
        {
            let human = if lower.contains("impersonation") {
                "Material hold overrides cannot be recorded while impersonating another user."
                    .to_owned()
            } else if lower.contains("denied") {
                bilibi_ui::forbidden("override a material hold")
            } else if !can_override {
                "This input lot is on material hold. Ask your administrator if you need access to draw it early."
                    .to_owned()
            } else if message.contains("Invalid hold override") {
                "Enter a valid hold override reason to draw held material early.".to_owned()
            } else {
                "This input lot is on material hold. Enter a hold override reason below to draw it early."
                    .to_owned()
            };
            if can_override {
                push_error(
                    &mut self.summary,
                    &mut self.errors,
                    "exec-hold-override-reason",
                    human.clone(),
                );
            } else {
                self.summary.push("exec-evidence", &human);
            }
            return human;
        }
        if message.starts_with("Start time") {
            push_error(
                &mut self.summary,
                &mut self.errors,
                "exec-started-at",
                message,
            );
            return message.to_owned();
        }
        self.summary.push("exec-evidence", message);
        message.to_owned()
    }
}
