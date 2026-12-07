//! The machine table's rows: each listed machine, and a row for each group (a Cloud Director
//! vApp, a Proxmox pool or a vSphere vApp) that two or more of them share, with its machines
//! under it while it's open.

use std::collections::HashMap;
use std::time::SystemTime;

use baud_core::{ConnectionId, ObjectRef, PowerState, VmGroup, VmSummary};
use baud_engine::VmRow;
use rune_kit::{SortDir, TableRowNesting};

use crate::{Popup, State, row_key, view};

/// What the table lists: the sidebar row selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    /// Every connection's machines.
    All,
    /// The starred machines and the machines of starred groups, on every connection.
    Favorites,
    Connection(ConnectionId),
}

impl Filter {
    /// The one connection listed, if it lists one.
    pub fn connection(self) -> Option<ConnectionId> {
        match self {
            Filter::Connection(c) => Some(c),
            Filter::All | Filter::Favorites => None,
        }
    }

    /// Whether it may list `conn`'s machines.
    pub fn covers(self, conn: ConnectionId) -> bool {
        self.connection().is_none_or(|c| c == conn)
    }

    fn lists(self, vm: &VmSummary, s: &State) -> bool {
        match self {
            Filter::Favorites => crate::favorites::shows(s, vm),
            _ => self.covers(vm.r#ref.conn),
        }
    }
}

/// One row of the machine table.
pub enum Row {
    /// A machine, by its index in `app.vms()`, and its group's row when it's under one.
    Vm {
        vm: usize,
        parent: Option<usize>,
    },
    Group(Group),
}

/// A group's row: the listed machines that share a group, two or more of them.
pub struct Group {
    pub group: VmGroup,
    /// Its listed machines, by index in `app.vms()`, in the table's order.
    pub members: Vec<usize>,
    /// Whether its machines show under it.
    pub open: bool,
}

impl Row {
    /// The machines the row stands for: its own, or its group's.
    pub fn machines(&self) -> &[usize] {
        match self {
            Row::Vm { vm, .. } => std::slice::from_ref(vm),
            Row::Group(g) => &g.members,
        }
    }

    pub fn key(&self, vms: &[VmRow]) -> String {
        match self {
            Row::Vm { vm, .. } => row_key(&vms[*vm].vm.r#ref),
            Row::Group(g) => row_key(&g.group.r#ref),
        }
    }

    pub fn nesting(&self) -> TableRowNesting {
        match self {
            Row::Vm { parent: None, .. } => TableRowNesting::leaf(0),
            Row::Vm {
                parent: Some(p), ..
            } => TableRowNesting::leaf(1).parent(*p),
            Row::Group(g) => TableRowNesting::branch(0, g.open),
        }
    }
}

impl Group {
    /// The machine the group's view reads the leases and permissions of: the first listed.
    pub fn lead<'a>(&self, vms: &'a [VmRow]) -> &'a VmRow {
        &vms[*self.members.iter().min().expect("a group has machines")]
    }

    /// The members' power state when they all share one.
    pub fn power(&self, vms: &[VmRow]) -> Option<PowerState> {
        let mut states = self.members.iter().map(|&i| vms[i].vm.power);
        let first = states.next()?;
        states.all(|p| p == first).then_some(first)
    }

    /// When the group's lease ends: the soonest of its machines'. They share it.
    pub fn expiry(&self, vms: &[VmRow]) -> Option<SystemTime> {
        let ends = self.members.iter();
        ends.filter_map(|&i| Some(vms[i].vm.expiry.as_ref()?.at))
            .min()
    }
}

/// What a sort by `col` orders a group by: its own name, state and lease; it has no OS or
/// address.
fn group_sort_key(g: &Group, vms: &[VmRow], col: &str) -> String {
    match col {
        "power" => format!("{:?}", g.power(vms).unwrap_or(PowerState::Partial)),
        "lease" => view::lease_sort_key(g.expiry(vms)),
        "os" | "ip" => String::new(),
        _ => g.group.name.to_lowercase(),
    }
}

/// Sorts `v` by `key`, turned round for a descending sort.
fn order<T>(v: &mut [T], dir: SortDir, key: impl FnMut(&T) -> String) {
    v.sort_by_cached_key(key);
    if dir == SortDir::Descending {
        v.reverse();
    }
}

impl State {
    /// The machine the table has selected, if it is still listed.
    pub fn selected(&self) -> Option<&VmRow> {
        match self.selected_row()? {
            Row::Vm { vm, .. } => self.app.vms().get(*vm),
            Row::Group(_) => None,
        }
    }

    /// The group whose row the table has selected, if it still shows.
    pub fn selected_group(&self) -> Option<&Group> {
        match self.selected_row()? {
            Row::Group(g) => Some(g),
            Row::Vm { .. } => None,
        }
    }

    fn selected_row(&self) -> Option<&Row> {
        let id = self.ui.table.selected().next()?;
        self.ui.rows.get(*self.ui.row_at.get(id)?)
    }

    pub fn sort_rows(&mut self, col: &str, dir: SortDir) {
        self.ui.table.set_sort(col, dir);
        self.reindex();
    }

    /// Opens or closes the group whose row is keyed `key`, until baud quits.
    pub fn toggle_group(&mut self, key: &str, open: bool) {
        let Some(Row::Group(g)) = self.ui.row_at.get(key).map(|&i| &self.ui.rows[i]) else {
            return;
        };
        let group = g.group.r#ref.clone();
        if open {
            self.ui.closed.remove(&group);
        } else {
            self.ui.closed.insert(group);
        }
        self.reindex();
    }

    /// Selects `vm`'s row, opening its group, and listing every machine if the list shown hides
    /// it.
    pub fn select_vm(&mut self, vm: &ObjectRef) {
        self.open_group_of(vm);
        let key = row_key(vm);
        if !self.ui.row_at.contains_key(&key) {
            self.set_filter(Filter::All);
        }
        self.ui.table.select(key);
    }

    /// Opens the group `vm` is in, if it's closed, so the machine's row shows.
    pub fn open_group_of(&mut self, vm: &ObjectRef) {
        let group = self.app.row(vm).and_then(|r| r.vm.group.as_ref());
        if group.is_some_and(|g| self.ui.closed.remove(&g.r#ref)) {
            self.reindex();
        }
    }

    pub(crate) fn reindex(&mut self) {
        let vms = self.app.vms();
        let filter = self.ui.filter;
        let listed = (0..vms.len()).filter(|&i| filter.lists(&vms[i].vm, self));
        let listed: Vec<usize> = listed.collect();
        let mut members: HashMap<&ObjectRef, Vec<usize>> = HashMap::new();
        for &i in &listed {
            if let Some(g) = &vms[i].vm.group {
                members.entry(&g.r#ref).or_default().push(i);
            }
        }
        // A group with two or more machines gets a row in place of the first; a machine alone
        // in its group, or in none, is a row of its own.
        let mut entries: Vec<Row> = Vec::new();
        for &i in &listed {
            let group = vms[i].vm.group.as_ref();
            match group.map(|g| (g, members.get(&g.r#ref).map_or(0, Vec::len))) {
                Some((g, 2..)) => {
                    let open = !self.ui.closed.contains(&g.r#ref);
                    let members = members.remove(&g.r#ref).unwrap_or_default();
                    entries.push(Row::Group(Group {
                        group: g.clone(),
                        members,
                        open,
                    }));
                }
                // Its group's row is in already.
                Some((_, 0)) => {}
                _ => entries.push(Row::Vm {
                    vm: i,
                    parent: None,
                }),
            }
        }
        // The sort orders the top rows and, within each group, its machines. With none set, by
        // name, as the engine lists them.
        let (col, dir) = self.ui.table.sort().unwrap_or(("name", SortDir::Ascending));
        order(&mut entries, dir, |row| match row {
            Row::Vm { vm, .. } => view::sort_key(&vms[*vm], col),
            Row::Group(g) => group_sort_key(g, vms, col),
        });
        let mut rows = Vec::with_capacity(listed.len());
        for mut row in entries {
            let mut under = Vec::new();
            if let Row::Group(g) = &mut row {
                order(&mut g.members, dir, |&i| view::sort_key(&vms[i], col));
                if g.open {
                    under.clone_from(&g.members);
                }
            }
            let at = rows.len();
            rows.push(row);
            rows.extend(under.into_iter().map(|vm| Row::Vm {
                vm,
                parent: Some(at),
            }));
        }
        self.ui.row_at = rows
            .iter()
            .enumerate()
            .map(|(i, r)| (r.key(vms), i))
            .collect();
        self.ui.counts.clear();
        for r in vms {
            *self.ui.counts.entry(r.vm.r#ref.conn).or_default() += 1;
        }
        self.ui.rows = rows;
        // Keep something selected so the inspector has content. A menu left open on the
        // machine that went would open again by itself if it came back.
        if self.selected_row().is_none() {
            self.ui.popup = Popup::None;
            match self.heir() {
                Some(key) => self.ui.table.select(key),
                None => self.ui.table.clear_selection(),
            }
        }
    }

    /// What takes over a selection whose row went: a machine's closed group, a group's one
    /// machine left, else the first machine, else the first row.
    fn heir(&self) -> Option<String> {
        let (vms, gone) = (self.app.vms(), self.ui.table.selected().next());
        let gone = gone.unwrap_or_default();
        let next = vms.iter().find_map(|r| {
            let (vm, group) = (row_key(&r.vm.r#ref), r.vm.group.as_ref()?);
            let group = row_key(&group.r#ref);
            match (vm == gone, group == gone) {
                (true, _) => Some(group),
                (_, true) => Some(vm),
                _ => None,
            }
        });
        let machine = self.ui.rows.iter().find(|r| matches!(r, Row::Vm { .. }));
        let first = machine.or(self.ui.rows.first()).map(|r| r.key(vms));
        next.filter(|k| self.ui.row_at.contains_key(k)).or(first)
    }
}
