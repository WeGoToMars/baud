/// Opaque continuation token for task history: a VCD page number or an offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor(pub String);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageRequest {
    pub cursor: Option<Cursor>,
    /// Providers clamp this to their own maximum (VCD: 128).
    pub size: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next: Option<Cursor>,
    pub total: Option<u64>,
}

impl<T> Page<T> {
    pub fn last(items: Vec<T>) -> Self {
        let total = Some(items.len() as u64);
        Self {
            items,
            next: None,
            total,
        }
    }
}
