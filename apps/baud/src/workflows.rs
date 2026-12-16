//! Headless user workflows with Rune. Tests here drive the app through rendered controls
//! and check the outcomes visible to the user or the peer.

mod about;
mod agents;
mod capture;

mod connections;

mod console;
mod groups;
mod inventory;
mod links;
mod media;
mod notes;
mod online;
mod provisioning;
mod tasks;

mod machine;

use baud_core::{ObjectRef, Provider};

use crate::testing::Rt;

fn select_vm(rt: &mut Rt, provider: &dyn Provider, name: &str) -> ObjectRef {
    let vm = futures::executor::block_on(provider.list_vms(false))
        .unwrap()
        .into_iter()
        .find(|vm| vm.name == name)
        .unwrap_or_else(|| panic!("{name} is in the provider's inventory"))
        .r#ref;
    let row = crate::row_key(&vm);
    rt.wait_for(name, |ui| ui.find(&row).is_some());
    rt.click(&row);
    vm
}

fn shows(ui: &rune::Runtime<crate::State>, words: &str) -> bool {
    ui.elements()
        .iter()
        .any(|el| !el.exiting && el.text.as_deref() == Some(words))
}
