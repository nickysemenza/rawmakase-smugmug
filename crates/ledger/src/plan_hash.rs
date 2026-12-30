//! A stable digest of an import plan. Every field is length-prefixed, so two
//! plans can't run together into the same bytes.
use sha2::{Digest, Sha256};

pub(crate) struct PlanHash(Sha256);

impl PlanHash {
    pub(crate) fn new() -> Self {
        Self(Sha256::new())
    }

    pub(crate) fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    pub(crate) fn update_str(&mut self, s: &str) {
        self.update(&(s.len() as u64).to_be_bytes());
        self.update(s.as_bytes());
    }

    pub(crate) fn update_opt_str(&mut self, s: Option<&str>) {
        self.update(&[u8::from(s.is_some())]);
        if let Some(s) = s {
            self.update_str(s);
        }
    }

    pub(crate) fn finish_hex(self) -> String {
        self.0
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}
