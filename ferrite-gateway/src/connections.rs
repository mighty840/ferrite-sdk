//! Limits how many connections to the HTTP ingest port are open at once, in
//! total and from one address, so that a device cannot use up the gateway's
//! memory and file descriptors or keep the other devices out.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

type Open = HashMap<IpAddr, usize>;

/// The open connections.
#[derive(Clone)]
pub struct Connections {
    total: usize,
    per_address: usize,
    open: Arc<Mutex<Open>>,
}

/// One open connection. Dropping it makes room for another.
pub struct Slot {
    address: IpAddr,
    open: Arc<Mutex<Open>>,
}

impl Connections {
    /// At most `total` at once, `per_address` of them from one address.
    pub fn new(total: usize, per_address: usize) -> Self {
        Self {
            total,
            per_address,
            open: Arc::default(),
        }
    }

    /// Room for a connection from `address`, or `None`.
    pub fn admit(&self, address: IpAddr) -> Option<Slot> {
        let mut open = lock(&self.open);
        let from_here = open.get(&address).copied().unwrap_or(0);
        if from_here >= self.per_address || open.values().sum::<usize>() >= self.total {
            return None;
        }
        open.insert(address, from_here + 1);
        Some(Slot {
            address,
            open: self.open.clone(),
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = lock(&self.open);
        match open.get_mut(&self.address) {
            Some(count) if *count > 1 => *count -= 1,
            // Forgotten, so that many addresses do not pile up.
            _ => {
                open.remove(&self.address);
            }
        }
    }
}

/// The counts are right after every step, also when a thread panicked.
fn lock(open: &Mutex<Open>) -> MutexGuard<'_, Open> {
    open.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_address_cannot_take_every_place() {
        let connections = Connections::new(3, 2);
        let [a, b, c] = [1, 2, 3].map(|n| IpAddr::from([10, 0, 0, n]));
        let first = connections.admit(a).expect("room");
        let _second = connections.admit(a).expect("room");
        assert!(connections.admit(a).is_none(), "too many from one address");
        let other = connections.admit(b).expect("room for another address");
        assert!(connections.admit(c).is_none(), "too many in total");

        drop(first);
        let _again = connections.admit(a).expect("a place is free again");
        drop(other);
        assert!(!lock(&connections.open).contains_key(&b));
    }
}
