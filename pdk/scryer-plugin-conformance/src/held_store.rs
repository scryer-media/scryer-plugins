//! The files the scripted host holds for one operation.

use std::collections::BTreeMap;

/// Why the store refuses a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreRefusal {
    /// The operation has no held files.
    NotAvailable,
    /// No file has this number, or it was released.
    UnknownFile,
    /// The host supplied the file.
    ReadOnly,
}

#[derive(Clone, Debug)]
struct HeldFile {
    bytes: Vec<u8>,
    writable: bool,
}

/// Holds nothing and refuses everything until [`open`](Self::open).
#[derive(Clone, Debug, Default)]
pub struct HeldStore {
    available: bool,
    files: BTreeMap<u32, HeldFile>,
    last: u32,
}

impl HeldStore {
    /// Start an operation that has held files. The files of the one before are
    /// gone, and their numbers are not used again.
    pub fn open(&mut self) {
        self.available = true;
        self.files.clear();
    }

    /// Start an operation that has none.
    pub fn close(&mut self) {
        self.available = false;
        self.files.clear();
    }

    /// The content of a file, as a reply that names it hands it over.
    pub fn content(&self, number: u32) -> Result<&[u8], StoreRefusal> {
        if !self.available {
            return Err(StoreRefusal::NotAvailable);
        }
        self.files
            .get(&number)
            .map(|file| file.bytes.as_slice())
            .ok_or(StoreRefusal::UnknownFile)
    }

    /// How many files are held.
    pub fn count(&self) -> usize {
        self.files.len()
    }

    /// Hold a file the host supplies.
    pub fn supply(&mut self, bytes: Vec<u8>) -> Result<u32, StoreRefusal> {
        self.insert(bytes, false)
    }

    /// Hold an empty file the component writes.
    pub fn create(&mut self) -> Result<u32, StoreRefusal> {
        self.insert(Vec::new(), true)
    }

    pub fn append(&mut self, number: u32, bytes: &[u8]) -> Result<(), StoreRefusal> {
        self.content(number)?;
        let file = self
            .files
            .get_mut(&number)
            .ok_or(StoreRefusal::UnknownFile)?;
        if !file.writable {
            return Err(StoreRefusal::ReadOnly);
        }
        file.bytes.extend_from_slice(bytes);
        Ok(())
    }

    pub fn release(&mut self, number: u32) {
        self.files.remove(&number);
    }

    fn insert(&mut self, bytes: Vec<u8>, writable: bool) -> Result<u32, StoreRefusal> {
        if !self.available {
            return Err(StoreRefusal::NotAvailable);
        }
        self.last += 1;
        self.files.insert(self.last, HeldFile { bytes, writable });
        Ok(self.last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_that_is_not_open_holds_nothing() {
        let mut store = HeldStore::default();
        assert_eq!(store.create(), Err(StoreRefusal::NotAvailable));
        assert_eq!(
            store.supply(b"file".to_vec()),
            Err(StoreRefusal::NotAvailable)
        );
        assert_eq!(store.content(1), Err(StoreRefusal::NotAvailable));
    }

    #[test]
    fn only_a_file_the_component_created_is_written() {
        let mut store = HeldStore::default();
        store.open();
        let written = store.create().unwrap();
        let supplied = store.supply(b"file".to_vec()).unwrap();
        store.append(written, b"one ").unwrap();
        store.append(written, b"two").unwrap();
        assert_eq!(store.append(supplied, b"x"), Err(StoreRefusal::ReadOnly));
        assert_eq!(store.content(written), Ok(b"one two".as_slice()));
        assert_eq!(store.content(supplied), Ok(b"file".as_slice()));
    }

    #[test]
    fn a_number_is_not_used_twice() {
        let mut store = HeldStore::default();
        store.open();
        let first = store.create().unwrap();
        store.release(first);
        assert_eq!(store.content(first), Err(StoreRefusal::UnknownFile));
        store.open();
        assert_ne!(store.create().unwrap(), first);
        assert_eq!(store.count(), 1);
    }
}
