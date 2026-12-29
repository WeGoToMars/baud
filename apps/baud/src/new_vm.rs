//! The "New VM" dialog: a blank VM (optionally booting an ISO from the platform's catalogs),
//! or one made from a local file — an ISO to upload and install from, a disk image of any
//! supported format, or an OVF/OVA appliance. A file comes in by dropping it on the dialog or
//! typing its path; the engine says what it is (`Engine::probe_image`).
//!
//! Create hands the job to the engine and closes the dialog: converting, uploading and
//! creating can take a long time, so progress and Cancel live in the sidebar's Activity list.

mod appliance;
mod source;
mod view;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use baud_core::tuning::{NEW_VM_CPUS, NEW_VM_DISK_GB, NEW_VM_MEMORY_MIB};
use baud_core::{
    Appliance, ConnectionId, ImageClass, IsoImage, LocalImage, NewVm, NewVmOptions, ObjectRef,
    Place, PropertyValues, Provider, Upload, VmSource,
};
use baud_engine::{ConnStatus, no_provisioning};
use rune::TextEdit;
use rune::machine::Attempt;
use rune_kit::{NumberFieldState, SelectState};

use crate::dialog::{self, Apply, Load, form};
use crate::{Modal, State};

pub use appliance::ApplianceForm;
pub(crate) use source::{Kinds, choose_file, file_field};
pub use view::dialog;

/// Where the new VM's first disk and OS come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// An empty disk and nothing in the drive.
    Blank,
    /// An empty disk and an ISO from the platform's catalogs in the drive.
    CatalogIso,
    /// A local file: an ISO to upload, a disk image or an appliance.
    File,
}

/// The open "New VM" dialog.
pub struct NewVmForm {
    pub conn: ConnectionId,
    /// Where the user may create VMs on `conn`.
    pub options: Load<NewVmOptions>,
    pub place: Option<ObjectRef>,
    /// The place's vApp it joins (a `Place::groups` id); `None` makes a new one.
    pub group: Option<String>,
    pub name: TextEdit,
    pub source: Source,
    /// The place's ISOs, once [`Source::CatalogIso`] asked for them.
    pub isos: Option<Load<Vec<IsoImage>>>,
    pub iso: Option<ObjectRef>,
    pub path: TextEdit,
    /// What the file at `path` is, once asked.
    pub image: Option<Load<LocalImage>>,
    /// Where an uploaded ISO goes, or where a disk image is staged.
    pub store: Option<ObjectRef>,
    pub cpus: NumberFieldState,
    pub memory_gb: NumberFieldState,
    pub disk_gb: NumberFieldState,
    pub guest_os: Option<String>,
    /// The appliance's size and property fields, once one is read.
    pub appliance: ApplianceForm,
    pub network: Option<String>,
    /// `None` is the place's default.
    pub storage: Option<String>,
    /// Expose hardware virtualization, where the platform can.
    pub nested: bool,
    pub power_on: bool,
    /// The pickers' lists, by key; one not here is closed.
    pub lists: HashMap<&'static str, SelectState>,
    /// A file is being dragged over the dialog.
    pub drop_hover: bool,
    /// Only ever refused: Create hands the VM to the engine and closes.
    pub apply: Apply,
}

impl NewVmForm {
    pub fn new(conn: ConnectionId, attempt: Attempt) -> Self {
        Self {
            conn,
            options: Load::Loading(attempt),
            place: None,
            group: None,
            name: TextEdit::new(""),
            source: Source::Blank,
            isos: None,
            iso: None,
            path: TextEdit::new(""),
            image: None,
            store: None,
            cpus: NumberFieldState::new(Some(f64::from(NEW_VM_CPUS))),
            memory_gb: NumberFieldState::new(Some(NEW_VM_MEMORY_MIB as f64 / 1024.0)),
            disk_gb: NumberFieldState::new(Some(NEW_VM_DISK_GB as f64)),
            guest_os: None,
            appliance: ApplianceForm::default(),
            network: None,
            storage: None,
            nested: false,
            power_on: false,
            lists: HashMap::new(),
            drop_hover: false,
            apply: Apply::Idle,
        }
    }

    fn options(&self) -> Option<&NewVmOptions> {
        self.options.ready()
    }

    fn place(&self) -> Option<&Place> {
        let place = self.place.as_ref()?;
        self.options()?.places.iter().find(|p| &p.r#ref == place)
    }

    /// The probed file, when it was read and is usable.
    pub fn image(&self) -> Option<&LocalImage> {
        self.image.as_ref()?.ready()
    }

    /// Why the chosen file can't go here: VCD and vSphere take disks baud converts, and it
    /// can't read some.
    fn unconvertible(&self) -> Option<&str> {
        let needs = self.options()?.needs_stream_optimized;
        self.image()?.unconvertible.as_deref().filter(|_| needs)
    }

    /// The kind of file chosen, while the source is a local file.
    fn file_class(&self) -> Option<ImageClass> {
        (self.source == Source::File)
            .then(|| self.image().map(|i| i.kind.class()))
            .flatten()
    }

    /// The appliance chosen, while the source is one.
    fn appliance(&self) -> Option<&Appliance> {
        let a = self.image()?.appliance.as_ref();
        a.filter(|_| self.file_class() == Some(ImageClass::Appliance))
    }

    /// Whether the platform takes an appliance's size and properties.
    fn takes_sizes(&self) -> bool {
        self.options()
            .is_some_and(|o| o.sizes_and_properties_refused.is_none())
    }

    /// The appliance's size, where the platform takes one.
    fn appliance_size(&self) -> Option<String> {
        self.appliance.size.clone().filter(|_| self.takes_sizes())
    }

    /// The appliance's properties as set, where the platform takes them.
    fn property_values(&self) -> PropertyValues {
        match self.appliance() {
            Some(a) if self.takes_sizes() => self.appliance.values(a),
            _ => PropertyValues::default(),
        }
    }

    /// The stores the chosen source can use.
    fn stores(&self) -> Vec<&baud_core::ImageStore> {
        match (self.place(), self.file_class()) {
            (Some(place), Some(class)) => stores_for(place, class),
            _ => Vec::new(),
        }
    }

    /// Whether the dialog shows a disk size: everything but an appliance, whose disks it names.
    fn has_disk_field(&self) -> bool {
        self.file_class() != Some(ImageClass::Appliance)
    }

    /// The smallest disk the source allows, in GB: a disk image's own size.
    fn min_disk_gb(&self) -> f64 {
        match (self.file_class(), self.image()) {
            (Some(ImageClass::Disk), Some(i)) => {
                gib_ceil(i.virtual_bytes.unwrap_or(i.file_bytes)) as f64
            }
            _ => 1.0,
        }
    }

    /// What stops Create, for its tooltip; `None` when it can go.
    pub fn problem(&self) -> Option<String> {
        let Some(o) = self.options() else {
            return Some("Loading where VMs can go…".into());
        };
        let name = baud_core::clean_name(&self.name.text, 80);
        if name.is_empty() {
            return Some("Name the VM".into());
        }
        if let Some(Err(e)) = o.vm_name.map(|rule| rule(&name)) {
            return Some(e.to_string());
        }
        if self.place().is_none() {
            return Some("Pick where the VM goes".into());
        }
        match self.source {
            Source::Blank => {}
            Source::CatalogIso if self.iso.is_none() => return Some("Pick an ISO".into()),
            Source::CatalogIso => {}
            Source::File => match &self.image {
                Some(Load::Loading(_)) => return Some("Reading the file…".into()),
                None if !self.path.text.trim().is_empty() => {
                    return Some("Press Return to read the file".into());
                }
                None => return Some("Drop a file or enter its path".into()),
                Some(Load::Failed(why)) => return Some(why.clone()),
                Some(Load::Ready(image))
                    if image.kind.class() == ImageClass::Optical && self.store.is_none() =>
                {
                    return Some(if self.stores().is_empty() {
                        "No store here takes ISOs".into()
                    } else {
                        "Pick where the ISO goes".into()
                    });
                }
                // Any provider lists none when you may upload to none of its stores; Proxmox also
                // lists none before 8.4, or without an import storage.
                Some(Load::Ready(image))
                    if image.kind.class() != ImageClass::Optical && self.stores().is_empty() =>
                {
                    return Some(
                        "No store here takes disk images\nProxmox VE needs 8.4+ with an import storage"
                            .into(),
                    );
                }
                Some(Load::Ready(_)) => {
                    if let Some(why) = self.unconvertible() {
                        return Some(why.into());
                    }
                }
            },
        }
        if let Some(a) = self.appliance() {
            let size = self.appliance_size();
            let problems = a.problems(size.as_deref(), &self.property_values());
            if let Some(why) = problems.into_iter().next() {
                return Some(why);
            }
        }
        let appliance = self.file_class() == Some(ImageClass::Appliance);
        if !appliance && (self.cpus.value().is_none() || self.memory_gb.value().is_none()) {
            return Some("Set CPUs and memory".into());
        }
        // Blank until picked, so nobody gets the list's first entry by accident.
        let listed = self.options().is_some_and(|o| !o.guest_os.is_empty());
        if !appliance && listed && self.guest_os.is_none() {
            return Some("Pick a guest OS".into());
        }
        if self.has_disk_field() && self.disk_gb.value().is_none() {
            return Some("Set the disk size".into());
        }
        None
    }

    /// The VM to create, and the ISO to upload first if there is one.
    pub fn spec(&self) -> Option<(NewVm, Option<Upload>)> {
        if self.problem().is_some() {
            return None;
        }
        let place = self.place()?;
        let disk_gib = self
            .disk_gb
            .value()
            .map(|g| g.ceil().max(1.0) as u64)
            .unwrap_or(1);
        let mut upload = None;
        let source = match self.source {
            Source::Blank => VmSource::Blank {
                disk_gib,
                iso: None,
            },
            Source::CatalogIso => {
                let iso = self
                    .isos
                    .as_ref()?
                    .ready()?
                    .iter()
                    .find(|i| Some(&i.r#ref) == self.iso.as_ref())?
                    .clone();
                VmSource::Blank {
                    disk_gib,
                    iso: Some(iso),
                }
            }
            Source::File => {
                let image = self.image()?.clone();
                match image.kind.class() {
                    ImageClass::Optical => {
                        upload = Some(Upload {
                            name: image.file_name(),
                            store: self.store.clone()?,
                            image,
                        });
                        VmSource::Blank {
                            disk_gib,
                            iso: None,
                        }
                    }
                    ImageClass::Disk => {
                        let own = gib_ceil(image.virtual_bytes.unwrap_or(image.file_bytes));
                        VmSource::Disk {
                            image,
                            grow_to_gib: (disk_gib > own).then_some(disk_gib),
                            store: self.store.clone(),
                        }
                    }
                    ImageClass::Appliance => VmSource::Appliance {
                        image,
                        store: self.store.clone(),
                        size: self.appliance_size(),
                        properties: self.property_values(),
                    },
                }
            }
        };
        let spec = NewVm {
            name: baud_core::clean_name(&self.name.text, 80),
            place: place.r#ref.clone(),
            storage: self.storage.clone(),
            network: self.network.clone(),
            cpus: self.cpus.value().map(|c| c.round().max(1.0) as u32),
            memory_mib: self
                .memory_gb
                .value()
                .map(|g| (g * 256.0).round().max(1.0) as u64 * 4), // VMware's 4 MB steps
            guest_os: self.guest_os.clone(),
            firmware: None,
            nested_virtualization: self.nested && self.options()?.nested_virtualization,
            source,
            power_on: self.power_on,
            group: self.group.clone(),
        };
        Some((spec, upload))
    }

    /// Picks the first choice of everything a place offers.
    pub fn pick_place(&mut self, place: Option<ObjectRef>) {
        self.place = place;
        let (network, store) = match self.place() {
            Some(p) => (
                p.networks.first().map(|n| n.id.clone()),
                p.stores.first().map(|s| s.r#ref.clone()),
            ),
            None => (None, None),
        };
        self.network = network;
        self.group = None;
        self.storage = None;
        self.store = store;
        self.isos = None;
        self.iso = None;
        self.fit_store();
    }

    /// Drops a guest OS picked on another connection that this one doesn't offer: each platform
    /// has its own ids.
    fn fit_guest_os(&mut self) {
        let Some(o) = self.options.ready() else {
            return;
        };
        let listed = |os: &String| o.guest_os.iter().any(|g| g.id == *os);
        if !self.guest_os.as_ref().is_some_and(listed) {
            self.guest_os = None;
        }
    }

    /// Keeps the store a choice the source can use.
    fn fit_store(&mut self) {
        let stores = self.stores();
        if !stores.iter().any(|s| Some(&s.r#ref) == self.store.as_ref()) {
            self.store = stores.first().map(|s| s.r#ref.clone());
        }
    }

    /// Fills in what the file just read says: a name, an appliance's hardware, a disk's size.
    fn took_image(&mut self) {
        let Some(Load::Ready(image)) = &self.image else {
            return;
        };
        if self.name.text.trim().is_empty() {
            let name = image
                .appliance
                .as_ref()
                .and_then(|a| a.name.clone())
                .unwrap_or_else(|| stem(&image.file_name()));
            self.name = TextEdit::new(baud_core::clean_name(&name, 80));
        }
        self.appliance = (image.appliance.as_ref())
            .map(ApplianceForm::new)
            .unwrap_or_default();
        match image.kind.class() {
            ImageClass::Appliance => self.fit_hardware(),
            ImageClass::Disk => self.disk_gb.set_value(Some(gib_ceil(
                image.virtual_bytes.unwrap_or(image.file_bytes),
            ) as f64)),
            ImageClass::Optical => {}
        }
        self.fit_store();
    }

    /// Selects appliance size `id`, updating CPU, memory, and unmodified property defaults.
    fn resize(&mut self, id: String) {
        let Some(a) = self.image().and_then(|i| i.appliance.clone()) else {
            return;
        };
        self.appliance.resize(&a, id);
        self.fit_hardware();
    }

    /// Applies the selected appliance size's CPU and memory defaults.
    fn fit_hardware(&mut self) {
        let image = self.image().and_then(|i| i.appliance.as_ref());
        let size = self.appliance.size.as_deref();
        let Some(hw) = image.and_then(|a| a.hardware(size)).cloned() else {
            return;
        };
        if let Some(c) = hw.cpus {
            self.cpus.set_value(Some(f64::from(c)));
        }
        if let Some(m) = hw.memory_mib {
            self.memory_gb.set_value(Some(m as f64 / 1024.0));
        }
    }
}

/// The stores at `place` a file of `class` can go to: ISO stores for an ISO, staging stores for
/// a disk image or an appliance.
pub fn stores_for(place: &Place, class: ImageClass) -> Vec<&baud_core::ImageStore> {
    let takes = |s: &&baud_core::ImageStore| match class {
        ImageClass::Optical => s.isos,
        ImageClass::Disk | ImageClass::Appliance => s.disks,
    };
    place.stores.iter().filter(takes).collect()
}

/// `bytes` in whole GiB, rounded up.
fn gib_ceil(bytes: u64) -> u64 {
    bytes.div_ceil(1 << 30).max(1)
}

/// A file name without its image extensions: "debian-12.qcow2.gz" → "debian-12".
fn stem(name: &str) -> String {
    let mut s = name;
    for _ in 0..2 {
        if let Some((head, ext)) = s.rsplit_once('.')
            && !head.is_empty()
            && ext.len() <= 5
        {
            s = head;
        }
    }
    s.to_owned()
}

/// Connections that can make VMs now, in sidebar order.
pub fn connections(s: &State) -> Vec<(ConnectionId, String)> {
    s.app
        .connections
        .iter()
        .filter(|c| {
            c.status == ConnStatus::Ready && s.app.platform(c.id).is_some_and(|p| p.provisioning)
        })
        .map(|c| (c.id, c.name.clone()))
        .collect()
}

/// Opens the dialog on the connection the list shows, or the first that can make VMs.
pub fn open(s: &mut State) {
    let conns = connections(s);
    let conn =
        s.ui.filter
            .connection()
            .filter(|f| conns.iter().any(|(c, _)| c == f))
            .or_else(|| conns.first().map(|(c, _)| *c));
    let Some(conn) = conn else { return };
    let attempt = s.ui.seq.next();
    if s.ui.open(Modal::NewVm(NewVmForm::new(conn, attempt))) {
        load(s, conn, attempt);
    }
}

/// Reads the connection's options into the open dialog.
fn load(s: &mut State, conn: ConnectionId, attempt: Attempt) {
    let read = |p: Arc<dyn Provider>| async move {
        let p = p.provisioning().ok_or_else(no_provisioning)?;
        p.options().await
    };
    dialog::ask(s, conn, attempt, read, |s, attempt, result| {
        let Modal::NewVm(f) = &mut s.ui.modal else {
            return;
        };
        if !f.options.take(attempt, result) {
            return;
        }
        let Load::Ready(o) = &f.options else { return };
        let place = o.places.first().map(|p| p.r#ref.clone());
        f.fit_guest_os();
        f.pick_place(place);
        if f.source == Source::CatalogIso {
            load_isos(s);
        }
    });
}

/// Reads the place's ISOs into the open dialog, unless it has them or asked.
fn load_isos(s: &mut State) {
    let attempt = s.ui.seq.next();
    let Modal::NewVm(f) = &mut s.ui.modal else {
        return;
    };
    let Some(place) = f.place.clone().filter(|_| f.isos.is_none()) else {
        return;
    };
    f.isos = Some(Load::Loading(attempt));
    let conn = f.conn;
    let read = |p: Arc<dyn Provider>| async move {
        let p = p.provisioning().ok_or_else(no_provisioning)?;
        p.isos_at(&place).await
    };
    dialog::ask(s, conn, attempt, read, |s, attempt, result| {
        if let Modal::NewVm(f) = &mut s.ui.modal
            && let Some(isos) = &mut f.isos
        {
            isos.take(attempt, result);
        }
    });
}

/// Reads what the file at `path` is.
pub fn probe(s: &mut State, path: PathBuf) {
    let attempt = s.ui.seq.next();
    let Modal::NewVm(f) = &mut s.ui.modal else {
        return;
    };
    f.source = Source::File;
    f.path = TextEdit::new(path.display().to_string());
    f.image = Some(Load::Loading(attempt));
    f.apply.edited();
    dialog::probe(s, path, attempt, |s, attempt, result| {
        if let Modal::NewVm(f) = &mut s.ui.modal
            && let Some(image) = &mut f.image
            && image.take(attempt, result)
        {
            f.took_image();
        }
    });
}

/// Hands the VM to the engine and closes the dialog; the sidebar shows how it goes.
pub fn create(s: &mut State) {
    let Modal::NewVm(f) = &s.ui.modal else { return };
    let Some((spec, upload)) = f.spec() else {
        return;
    };
    let conn = f.conn;
    let Some(engine) = &s.engine else { return };
    match upload {
        Some(iso) => engine.upload_and_create_vm(conn, iso, spec),
        None => engine.create_vm(conn, spec),
    };
    dialog::close(s);
}

fn form_mut(s: &mut State) -> &mut NewVmForm {
    form!(s, NewVm)
}

fn edit(s: &mut State, f: impl FnOnce(&mut NewVmForm)) {
    let form = form_mut(s);
    f(form);
    form.apply.edited();
}

/// Switches the dialog to another connection, keeping what was typed, the file, and the guest OS
/// if the new connection offers it.
fn switch_connection(s: &mut State, id: String) {
    let Some(conn) = connections(s)
        .into_iter()
        .map(|(c, _)| c)
        .find(|c| c.0.to_string() == id)
    else {
        return;
    };
    let attempt = s.ui.seq.next();
    let f = form_mut(s);
    if f.conn == conn {
        return;
    }
    f.conn = conn;
    f.options = Load::Loading(attempt);
    f.place = None;
    f.isos = None;
    f.iso = None;
    f.store = None;
    f.apply.edited();
    load(s, conn, attempt);
}

#[cfg(test)]
mod tests {
    use baud_core::mock::MockProvider;

    use super::*;
    use crate::testing::{SIZE, demo, modal};

    /// A guest OS picked on one connection stays on another only where that one offers it: a
    /// Proxmox id would be refused, or misread, by Cloud Director.
    #[test]
    fn switching_connection_drops_a_guest_os_it_doesnt_offer() {
        let (mut rt, _provider) = demo(SIZE);
        let second = MockProvider::demo(ConnectionId::new());
        let other = second.info().conn;
        rt.state.engine.as_ref().unwrap().add_provider(second);
        rt.pump_until("both connections", |s| connections(s).len() == 2);
        rt.update(|s, _| open(s));
        let loaded = |s: &State| {
            modal!(s, NewVm).is_some_and(|f| f.options().is_some() && f.place().is_some())
        };
        rt.pump_until("the options", loaded);
        let first = modal!(rt.state, NewVm).unwrap().conn;
        assert_ne!(first, other);
        let offered = (modal!(rt.state, NewVm).unwrap().options().unwrap().guest_os[0].id).clone();
        for (os, to, kept) in [(offered.as_str(), other, true), ("l26", first, false)] {
            rt.update(move |s, _| {
                form_mut(s).guest_os = Some(os.to_owned());
                switch_connection(s, to.0.to_string());
            });
            rt.pump_until("the new options", loaded);
            let f = modal!(rt.state, NewVm).unwrap();
            assert_eq!((f.conn, f.guest_os.is_some()), (to, kept), "{os}");
        }
    }
}
