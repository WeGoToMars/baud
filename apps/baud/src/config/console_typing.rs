//! Per-machine agent typing speeds in the connections file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use baud_core::tuning::TYPE_INTERVAL;
use baud_core::{ConnectionId, ObjectKind, ObjectRef};
use serde::Deserialize;
use serde::de::IntoDeserializer;
use toml_edit::{DocumentMut, Value};

const TABLE: &str = "console_typing";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Speed {
    #[default]
    Standard,
    Fast,
    Turbo,
}

impl Speed {
    pub fn interval(self) -> Duration {
        match self {
            Self::Standard => TYPE_INTERVAL,
            Self::Fast => Duration::from_millis(5),
            Self::Turbo => Duration::ZERO,
        }
    }
}

#[derive(Debug, Default)]
pub struct Settings {
    pub overrides: HashMap<ObjectRef, Speed>,
    pub file: Option<PathBuf>,
}

impl Settings {
    pub fn speed(&self, vm: &ObjectRef) -> Speed {
        self.overrides.get(vm).copied().unwrap_or_default()
    }
}

pub(super) fn read(doc: &DocumentMut, path: &Path, problems: &mut Vec<String>) -> Settings {
    let mut settings = Settings {
        file: Some(path.to_owned()),
        ..Settings::default()
    };
    let Some(item) = doc.get(TABLE) else {
        return settings;
    };
    let Some(connections) = item.as_table_like() else {
        problems.push("[console_typing] should be a table".into());
        return settings;
    };
    for (key, item) in connections.iter() {
        let conn = ConnectionId::deserialize(Value::from(key).into_deserializer()).ok();
        let (Some(conn), Some(machines)) = (conn, item.as_table_like()) else {
            problems.push(format!(
                "In [console_typing], {key} should be a connection's table"
            ));
            continue;
        };
        for (id, item) in machines.iter() {
            let speed = match item.as_str() {
                Some("fast") => Speed::Fast,
                Some("turbo") => Speed::Turbo,
                _ => {
                    problems.push(format!("In [console_typing], {id} should be fast or turbo"));
                    continue;
                }
            };
            settings
                .overrides
                .insert(ObjectRef::new(conn, ObjectKind::Vm, id), speed);
        }
    }
    settings
}

pub fn save(
    file: &Path,
    vm: &ObjectRef,
    speed: Speed,
) -> impl FnOnce() -> Result<(), String> + Send + 'static {
    let conn = vm.conn.0.to_string();
    let id = vm.id.clone();
    super::write::edit(file, move |doc| {
        let table = super::write::table_mut(doc.as_table_mut(), TABLE)?;
        let machines = super::write::table_mut(table, &conn)?;
        match speed {
            Speed::Standard => drop(machines.remove(id.as_str())),
            Speed::Fast => super::write::set(machines, id.as_str(), "fast"),
            Speed::Turbo => super::write::set(machines, id.as_str(), "turbo"),
        }
        Ok(())
    })
}
