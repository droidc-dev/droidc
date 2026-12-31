//! Which eventfd is polled in place of which file.
//!
//! A fixed table: the exports run inside every `epoll_ctl` of the process and must not allocate
//! (a program that replaces `malloc` may call in while its allocator starts, droidc #221).

/// One stand-in: `eventfd` is registered in epoll instance `epfd` in place of `fd`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub epfd: i32,
    pub fd: i32,
    pub eventfd: i32,
}

/// The stand-ins of a process. More than [`Table::CAP`] at once are refused (the caller sees the
/// kernel's `EPERM`); a compositor polls a handful of buffers at a time.
#[derive(Debug)]
pub struct Table {
    entries: [Entry; Table::CAP],
    len: usize,
}

impl Default for Table {
    fn default() -> Self {
        Self::new()
    }
}

impl Table {
    pub const CAP: usize = 256;

    pub const fn new() -> Self {
        Self {
            entries: [Entry {
                epfd: -1,
                fd: -1,
                eventfd: -1,
            }; Self::CAP],
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn is_full(&self) -> bool {
        self.len == Self::CAP
    }

    /// The eventfd polled in place of `fd` in `epfd`.
    pub fn get(&self, epfd: i32, fd: i32) -> Option<i32> {
        self.entries[..self.len]
            .iter()
            .find(|e| e.epfd == epfd && e.fd == fd)
            .map(|e| e.eventfd)
    }

    /// Records a stand-in. `false` when the table is full.
    pub fn insert(&mut self, entry: Entry) -> bool {
        if self.is_full() {
            return false;
        }
        self.entries[self.len] = entry;
        self.len += 1;
        true
    }

    /// Forgets the stand-in for `fd` in `epfd` and returns its eventfd, for the caller to close.
    pub fn remove(&mut self, epfd: i32, fd: i32) -> Option<i32> {
        let i = self.entries[..self.len]
            .iter()
            .position(|e| e.epfd == epfd && e.fd == fd)?;
        let eventfd = self.entries[i].eventfd;
        self.len -= 1;
        self.entries[i] = self.entries[self.len];
        Some(eventfd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(epfd: i32, fd: i32, eventfd: i32) -> Entry {
        Entry { epfd, fd, eventfd }
    }

    #[test]
    fn a_stand_in_is_found_by_its_epoll_instance_and_file() {
        let mut t = Table::new();
        assert!(t.insert(entry(3, 7, 20)));
        assert!(t.insert(entry(4, 7, 21)));
        assert_eq!(t.get(3, 7), Some(20));
        assert_eq!(t.get(4, 7), Some(21));
        assert_eq!(t.get(3, 8), None);
    }

    #[test]
    fn removing_one_keeps_the_others() {
        let mut t = Table::new();
        for i in 0..5 {
            assert!(t.insert(entry(3, i, 100 + i)));
        }
        assert_eq!(t.remove(3, 1), Some(101));
        assert_eq!(t.remove(3, 1), None);
        assert_eq!(t.len(), 4);
        for i in [0, 2, 3, 4] {
            assert_eq!(t.get(3, i), Some(100 + i));
        }
    }

    #[test]
    fn a_full_table_refuses_more() {
        let mut t = Table::new();
        for i in 0..Table::CAP as i32 {
            assert!(t.insert(entry(3, i, 1000 + i)));
        }
        assert!(t.is_full());
        assert!(!t.insert(entry(3, 9999, 1)));
        assert_eq!(t.remove(3, 0), Some(1000));
        assert!(t.insert(entry(3, 9999, 1)));
    }
}
