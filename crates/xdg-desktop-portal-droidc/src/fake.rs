//! A host for tests: it keeps what it was asked.

use crate::error::Result;
use crate::host::{Feature, Host, Request};
use std::sync::{Arc, Mutex, PoisonError};

#[derive(Default)]
pub struct Fake {
    features: Vec<Feature>,
    requests: Mutex<Vec<Request>>,
    /// The screen's node, up while this is set and the last request shares the screen.
    pub screen: Mutex<Option<u32>>,
}

impl Fake {
    pub fn new() -> Arc<Fake> {
        Fake::with(&Feature::ALL)
    }

    pub fn with(features: &[Feature]) -> Arc<Fake> {
        Arc::new(Fake {
            features: features.to_vec(),
            ..Fake::default()
        })
    }

    /// What it was asked so far.
    pub fn requests(&self) -> Vec<Request> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Waits for the `n`th request, counted from 0.
    pub fn request(&self, n: usize) -> Request {
        for _ in 0..500 {
            if let Some(r) = self.requests().get(n) {
                return r.clone();
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the host was not asked: {:?}", self.requests());
    }
}

impl Host for Fake {
    fn features(&self) -> Vec<Feature> {
        self.features.clone()
    }

    fn request(&self, request: Request) -> Result<()> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request);
        Ok(())
    }

    fn screen_node(&self) -> Option<u32> {
        let shared = self.requests().last() == Some(&Request::ShareScreen { on: true });
        let node = *self.screen.lock().unwrap_or_else(PoisonError::into_inner);
        node.filter(|_| shared)
    }
}
