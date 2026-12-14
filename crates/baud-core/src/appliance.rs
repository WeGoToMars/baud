//! Parsed OVF/OVA appliance metadata: VMs, per-size hardware, configurable properties, and
//! shared size/property validation used by the UI, MCP, and providers.

use std::collections::BTreeMap;

use crate::boot::Firmware;
use crate::format::size_label;

/// Parsed OVF appliance descriptor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Appliance {
    pub name: Option<String>,
    pub vms: Vec<ApplianceVm>,
    /// Deployment sizes (`DeploymentOptionSection`) in OVF order, empty if none are defined.
    pub sizes: Vec<ApplianceSize>,
    /// Properties (`ProductSection`s) in OVF order, including non-configurable ones
    /// ([`ApplianceProperty::configurable`]).
    pub properties: Vec<ApplianceProperty>,
}

/// An appliance deployment size (OVF `Configuration`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplianceSize {
    /// `ovf:id` passed to the platform.
    pub id: String,
    pub label: String,
    pub description: Option<String>,
    /// True for the OVF default (`ovf:default`, or the first size if none is marked).
    pub default: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplianceVm {
    pub name: String,
    /// The OVF's OS description or VMware `osType`, e.g. "ubuntu64Guest".
    pub os: Option<String>,
    pub firmware: Option<Firmware>,
    /// Hardware at each entry in [`Appliance::sizes`] (or a single entry when unsized).
    pub hardware: Vec<ApplianceHardware>,
}

/// A VM's hardware at one size.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplianceHardware {
    pub cpus: Option<u32>,
    pub memory_mib: Option<u64>,
    pub nics: u32,
    /// Each disk's capacity, in the order its hardware lists them.
    pub disk_bytes: Vec<u64>,
}

/// One OVF property.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplianceProperty {
    /// Property ID (`class.key.instance`) used by vSphere `propertyMapping` and the OVF environment.
    pub id: String,
    /// Display `Label`, falling back to the property key.
    pub label: String,
    pub description: Option<String>,
    /// Preceding `Category` within the section.
    pub category: Option<String>,
    pub kind: PropertyKind,
    /// Allowed values (`ValueMap{…}`); empty when unconstrained.
    pub choices: Vec<String>,
    /// Default `ovf:value` (empty if unset).
    pub default: String,
    /// Size-specific default overrides (`(size_id, value)`).
    pub size_defaults: Vec<(String, String)>,
    /// `ovf:password`: masked in UI/logs and never echoed in errors.
    pub password: bool,
    /// `ovf:userConfigurable`: editable by the user; non-configurable properties keep their OVF defaults.
    pub configurable: bool,
}

/// What a property's value is, from its `ovf:type` and qualifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PropertyKind {
    /// Any text, between `MinLen` and `MaxLen` characters when those are given.
    Text {
        min_len: Option<u32>,
        max_len: Option<u32>,
    },
    Boolean,
    /// A whole number within its type's range, narrowed by `MinValue` and `MaxValue`.
    Integer {
        min: i64,
        max: i64,
    },
    /// `real32` or `real64`.
    Real,
}

/// Formats `class.key.instance`, omitting any empty or absent parts.
pub fn property_id(class: Option<&str>, key: &str, instance: Option<&str>) -> String {
    let parts = [class, Some(key), instance];
    let parts: Vec<&str> = parts
        .into_iter()
        .flatten()
        .filter(|p| !p.is_empty())
        .collect();
    parts.join(".")
}

/// User-supplied property values keyed by [`ApplianceProperty::id`].
/// `Debug` prints only keys so password values are never logged.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct PropertyValues(pub BTreeMap<String, String>);

impl std::fmt::Debug for PropertyValues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

impl ApplianceProperty {
    /// Its default at size `size` (`None`: the appliance's default size).
    pub fn default_at(&self, size: Option<&str>) -> &str {
        let at = |id: &str| self.size_defaults.iter().find(|(s, _)| s == id);
        match size.and_then(at) {
            Some((_, v)) => v,
            None => &self.default,
        }
    }

    /// Validates `value` and returns a short requirement phrase if invalid (never echoing `value`).
    pub fn why_not(&self, value: &str) -> Option<String> {
        if !self.choices.is_empty() {
            return (!self.choices.iter().any(|c| c == value))
                .then(|| format!("one of {}", self.choices.join(", ")));
        }
        match self.kind {
            // VMware's appliances write "True" and "False".
            PropertyKind::Boolean => (!["true", "false"]
                .iter()
                .any(|b| value.eq_ignore_ascii_case(b)))
            .then(|| "true or false".into()),
            PropertyKind::Integer { min, max } => match value.trim().parse::<i64>() {
                Ok(n) if (min..=max).contains(&n) => None,
                _ => Some(format!("a whole number from {min} to {max}")),
            },
            PropertyKind::Real => match value.trim().parse::<f64>() {
                Ok(n) if n.is_finite() => None,
                _ => Some("a number".into()),
            },
            PropertyKind::Text { min_len, max_len } => {
                let n = value.chars().count() as u64;
                let (min, max) = (min_len.map(u64::from), max_len.map(u64::from));
                let chars = |n: u64| format!("{n} character{}", if n == 1 { "" } else { "s" });
                match (min, max) {
                    (Some(a), Some(b)) if !(a..=b).contains(&n) && a == b => {
                        Some(format!("exactly {}", chars(a)))
                    }
                    (Some(a), Some(b)) if !(a..=b).contains(&n) => {
                        Some(format!("{a} to {b} characters"))
                    }
                    (Some(a), None) if n < a => Some(format!("at least {}", chars(a))),
                    (None, Some(b)) if n > b => Some(format!("at most {}", chars(b))),
                    _ => None,
                }
            }
        }
    }

    /// [`Self::why_not`] as a sentence that names it by its label.
    pub fn problem(&self, value: &str) -> Option<String> {
        Some(format!("{}: {}.", self.label, self.why_not(value)?))
    }
}

impl Appliance {
    /// The size `id` names, or the default one; `None` when it has no sizes or no such size.
    pub fn size(&self, id: Option<&str>) -> Option<&ApplianceSize> {
        match id {
            Some(id) => self.sizes.iter().find(|s| s.id == id),
            None => self.sizes.iter().find(|s| s.default),
        }
    }

    /// Its (only) VM's hardware at size `id`, or at the default; `None` for a size it doesn't
    /// have.
    pub fn hardware(&self, size: Option<&str>) -> Option<&ApplianceHardware> {
        let at = match self.size(size) {
            Some(s) => self.sizes.iter().position(|x| x == s)?,
            None if size.is_some() => return None,
            None => 0,
        };
        self.vms.first()?.hardware.get(at)
    }

    /// The properties the user may set.
    pub fn settable(&self) -> impl Iterator<Item = &ApplianceProperty> {
        self.properties.iter().filter(|p| p.configurable)
    }

    /// Validates `size` and `values`, returning user-facing error messages without echoing values.
    pub fn problems(&self, size: Option<&str>, values: &PropertyValues) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(id) = size.filter(|id| self.size(Some(id)).is_none()) {
            let ids: Vec<&str> = self.sizes.iter().map(|s| s.id.as_str()).collect();
            let has = match ids.as_slice() {
                [] => "This appliance has no sizes.".to_owned(),
                [one] => format!("Its only size is {one}."),
                _ => format!("Its sizes are {}.", ids.join(", ")),
            };
            out.push(format!("There's no size \"{id}\". {has}"));
        }
        let unknown: Vec<&str> = (values.0.keys())
            .filter(|id| !self.settable().any(|p| p.id == **id))
            .map(String::as_str)
            .collect();
        if !unknown.is_empty() {
            let names = unknown.join("\", \"");
            let missing = match unknown.len() {
                1 => format!("There's no property \"{names}\"."),
                _ => format!("There are no properties \"{names}\"."),
            };
            let ids: Vec<&str> = self.settable().map(|p| p.id.as_str()).collect();
            let has = match ids.as_slice() {
                [] => "This appliance has none to set.".to_owned(),
                [one] => format!("The only one to set is {one}."),
                _ => format!("The ones to set are {}.", ids.join(", ")),
            };
            out.push(format!("{missing} {has}"));
        }
        for p in self.settable() {
            if let Some(why) = values.0.get(&p.id).and_then(|v| p.problem(v)) {
                out.push(why);
            }
        }
        out
    }

    /// Resolves all properties in OVF order for `size` with user `values` applied over defaults.
    pub fn values_at<'a>(
        &'a self,
        size: Option<&str>,
        values: &'a PropertyValues,
    ) -> Vec<(&'a str, &'a str)> {
        let size = self.size(size).map(|s| s.id.as_str());
        (self.properties.iter())
            .map(|p| {
                let set = values.0.get(&p.id).filter(|_| p.configurable);
                (
                    p.id.as_str(),
                    set.map_or(p.default_at(size), String::as_str),
                )
            })
            .collect()
    }
}

impl ApplianceHardware {
    /// Short hardware summary (e.g. `"2 CPUs · 512 MB · 80 MB of disks"`) for sizes without a description.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(c) = self.cpus {
            parts.push(format!("{c} CPU{}", if c == 1 { "" } else { "s" }));
        }
        if let Some(m) = self.memory_mib {
            parts.push(size_label(m << 20));
        }
        if !self.disk_bytes.is_empty() {
            parts.push(format!(
                "{} of disks",
                size_label(self.disk_bytes.iter().sum())
            ));
        }
        parts.join(" · ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prop(id: &str, kind: PropertyKind, choices: &[&str]) -> ApplianceProperty {
        ApplianceProperty {
            id: id.into(),
            label: id.to_uppercase(),
            description: None,
            category: None,
            kind,
            choices: choices.iter().map(|c| c.to_string()).collect(),
            default: String::new(),
            size_defaults: vec![("large".into(), "8".into())],
            password: false,
            configurable: true,
        }
    }

    fn values(pairs: &[(&str, &str)]) -> PropertyValues {
        PropertyValues(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    /// One function decides for the dialog, MCP and the providers: unknown sizes and ids list
    /// the real ones, and each bad value says why under its label without repeating it.
    #[test]
    fn checks_sizes_ids_and_values_without_repeating_them() {
        let size = |id: &str, default| ApplianceSize {
            id: id.into(),
            label: id.into(),
            description: None,
            default,
        };
        let mut fixed = prop("build", PropertyKind::Boolean, &[]);
        fixed.configurable = false;
        let mut secret = prop(
            "root.password",
            PropertyKind::Text {
                min_len: Some(8),
                max_len: None,
            },
            &[],
        );
        secret.password = true;
        let a = Appliance {
            sizes: vec![size("small", true), size("large", false)],
            properties: vec![
                prop("workers", PropertyKind::Integer { min: 1, max: 64 }, &[]),
                prop(
                    "mode",
                    PropertyKind::Text {
                        min_len: None,
                        max_len: None,
                    },
                    &["dhcp", "static"],
                ),
                prop("ssh", PropertyKind::Boolean, &[]),
                secret,
                fixed,
            ],
            ..Appliance::default()
        };
        let ok = values(&[
            ("workers", "64"),
            ("mode", "static"),
            ("ssh", "true"),
            ("root.password", "12345678"),
        ]);
        assert!(a.problems(Some("large"), &ok).is_empty());
        let bad = values(&[
            ("workers", "65"),
            ("mode", "Static"),
            ("ssh", "yes"),
            ("root.password", "hunter2"),
            ("build", "x"),
        ]);
        assert_eq!(
            a.problems(Some("huge"), &bad),
            [
                "There's no size \"huge\". Its sizes are small, large.",
                "There's no property \"build\". The ones to set are workers, mode, ssh, root.password.",
                "WORKERS: a whole number from 1 to 64.",
                "MODE: one of dhcp, static.",
                "SSH: true or false.",
                "ROOT.PASSWORD: at least 8 characters.",
            ]
        );
        let two = values(&[("build", "x"), ("arch", "y")]);
        assert_eq!(
            a.problems(None, &two),
            [
                "There are no properties \"arch\", \"build\". The ones to set are workers, mode, ssh, root.password."
            ]
        );
        // The guest gets every property, the size's own defaults, and only settable values.
        let at = a.values_at(Some("large"), &bad);
        assert_eq!(at[0], ("workers", "65"));
        assert_eq!(at[4], ("build", "8"), "not settable: the size's default");
        assert_eq!(a.values_at(None, &values(&[]))[0], ("workers", ""));
    }

    #[test]
    fn property_ids_drop_absent_parts() {
        assert_eq!(
            property_id(Some("vami"), "ip0", Some("VM_1")),
            "vami.ip0.VM_1"
        );
        assert_eq!(property_id(None, "hostname", Some("")), "hostname");
        assert_eq!(format!("{:?}", values(&[("pw", "hunter2")])), "{\"pw\"}");
    }
}
