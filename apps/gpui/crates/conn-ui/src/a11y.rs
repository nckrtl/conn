//! macOS Accessibility (`AXUIElement` / AccessKit) ergonomics for `conn-app`.
//!
//! GPUI (`gpui-pre = 0.3.11`) runs `accesskit_macos::SubclassingAdapter` on every window,
//! exposing any element with both an `.id(...)` and a non-`None` `.role(Role::...)` to macOS
//! Accessibility clients (VoiceOver, Accessibility Inspector, and Nick's native `Annotator` app).
//!
//! Every helper here sets:
//! - `Role` (`kAXRoleAttribute` / `kAXSubroleAttribute`),
//! - `accessibility_id` (`kAXIdentifierAttribute` — stable, grep-friendly key mapping back to Rust),
//! - `aria_label` (`kAXTitleAttribute` / `kAXDescriptionAttribute`).

use std::collections::HashMap;

use gpui_kit::{Role, SharedString, StatefulInteractiveElement, Toggled};

/// Assigns GPUI and accessibility IDs for one list during a render.
#[derive(Debug)]
pub struct ListRowIds {
    namespace: SharedString,
    occurrences: HashMap<String, usize>,
}

impl ListRowIds {
    /// Start assigning IDs in the given list namespace.
    pub fn new(namespace: impl Into<SharedString>) -> Self {
        Self {
            namespace: namespace.into(),
            occurrences: HashMap::new(),
        }
    }

    /// Keep the first row's ID stable. Number repeats before the key so punctuation
    /// in a key cannot collide with the occurrence number.
    pub fn id_for(&mut self, key: &str) -> SharedString {
        let count = self.occurrences.entry(key.to_owned()).or_default();
        *count += 1;
        if *count == 1 {
            format!("{}.{key}", self.namespace).into()
        } else {
            format!("{}[{count}].{key}", self.namespace).into()
        }
    }
}

/// Ergonomic accessibility builders for any stateful GPUI element (`div().id(...)`).
pub trait ConnA11yExt: StatefulInteractiveElement + Sized {
    /// Exposes this element with an explicit AccessKit `role`, stable `AXIdentifier`, and label.
    fn a11y(
        self,
        role: Role,
        ax_id: impl Into<SharedString>,
        label: impl Into<SharedString>,
    ) -> Self {
        self.role(role).accessibility_id(ax_id).aria_label(label)
    }

    /// Same as [`Self::a11y`] plus supplementary `AXHelp` / `AXDescription` text.
    fn a11y_desc(
        self,
        role: Role,
        ax_id: impl Into<SharedString>,
        label: impl Into<SharedString>,
        description: impl Into<SharedString>,
    ) -> Self {
        self.role(role)
            .accessibility_id(ax_id)
            .aria_label(label)
            .aria_description(description)
    }

    /// Exposes an interactive button (`AXButton`).
    fn a11y_button(self, ax_id: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        self.a11y(Role::Button, ax_id, label)
    }

    /// Exposes a structural container group (`AXGroup`).
    fn a11y_group(self, ax_id: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        self.a11y(Role::Group, ax_id, label)
    }

    /// Exposes a landmark region (`AXGroup` / `AXLandmarkRegion`).
    fn a11y_region(self, ax_id: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        self.a11y(Role::Region, ax_id, label)
    }

    /// Exposes a tab (`AXRadioButton` / `AXTab`) with selected state.
    fn a11y_tab(
        self,
        ax_id: impl Into<SharedString>,
        label: impl Into<SharedString>,
        selected: bool,
    ) -> Self {
        self.a11y(Role::Tab, ax_id, label).aria_selected(selected)
    }

    /// Exposes a toggle switch (`AXCheckBox` / `AXSwitch`) with checked state.
    fn a11y_switch(
        self,
        ax_id: impl Into<SharedString>,
        label: impl Into<SharedString>,
        checked: bool,
    ) -> Self {
        self.a11y(Role::Switch, ax_id, label)
            .aria_toggled(if checked {
                Toggled::True
            } else {
                Toggled::False
            })
    }
}

impl<E: StatefulInteractiveElement> ConnA11yExt for E {}

#[cfg(test)]
mod tests {
    use gpui_kit::{InteractiveElement as _, Role, StatefulInteractiveElement as _, Toggled, div};

    use super::{ConnA11yExt as _, ListRowIds};

    #[test]
    fn list_row_ids_distinguish_repeated_keys_and_keep_unique_ids_stable() {
        let mut ids = ListRowIds::new("panel.table");
        let first = ids.id_for("users");
        let other = ids.id_for("users[2]");
        let second = ids.id_for("users");
        let third = ids.id_for("users");
        assert_eq!(&*first, "panel.table.users", "keep the existing ID");
        assert_ne!(second, first, "first and second occurrences must differ");
        assert_ne!(third, second, "each repeated key needs its own ID");
        assert_ne!(second, other, "keys may contain occurrence-like suffixes");

        let mut next_render = ListRowIds::new("panel.table");
        assert_eq!(
            next_render.id_for("users[2]"),
            other,
            "unrelated rows can move"
        );
        assert_eq!(
            next_render.id_for("users"),
            first,
            "the first occurrence is stable"
        );
        assert_eq!(
            next_render.id_for("users"),
            second,
            "repeated occurrences are stable"
        );
    }

    #[test]
    fn list_row_ids_are_unique_for_empty_and_delimiter_like_keys() {
        let mut seen = std::collections::HashSet::new();
        for list in ["panel.tools", "panel.prompts"] {
            let mut ids = ListRowIds::new(list);
            for _ in 0..3 {
                for key in ["", ".", "[2].", "工具"] {
                    assert!(
                        seen.insert(ids.id_for(key)),
                        "duplicate row ID for {list} and {key:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn helpers_compile_and_chain_cleanly_on_stateful_divs() {
        let _btn = div()
            .id("test-btn")
            .a11y_button("test.button", "Test button");
        let _grp = div().id("test-grp").a11y_group("test.group", "Test group");
        let _reg = div()
            .id("test-reg")
            .a11y_region("test.region", "Test region");
        let _tab = div().id("test-tab").a11y_tab("test.tab", "Test tab", true);
        let _sw = div()
            .id("test-sw")
            .a11y_switch("test.switch", "Test switch", false);
        let _custom = div()
            .id("test-custom")
            .a11y_desc(Role::Toolbar, "test.toolbar", "Toolbar", "Actions")
            .aria_toggled(Toggled::True);
    }
}
