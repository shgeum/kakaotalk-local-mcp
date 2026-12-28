use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Map, Value, json};

use crate::errors::{Error, Result};
use crate::fingerprint::{sha256_hex, text_hash};

pub fn opaque_hash(value: &str) -> String {
    sha256_hex(value.as_bytes())
}

/// Seconds since the Unix epoch, as stored in the state database.
pub fn unix_time() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

#[derive(Debug, Clone)]
pub struct PreparedOperation {
    pub operation_id: String,
    pub confirmation_code: String,
    pub room_id: String,
    pub expected_fingerprint: String,
    pub text: String,
    pub text_hash: String,
    pub idempotency_hash: String,
    pub created_at: f64,
    pub expires_at: f64,
    pub status: &'static str,
}

impl PreparedOperation {
    /// Everything except the draft text.
    pub fn public(&self) -> Map<String, Value> {
        let Value::Object(public) = json!({
            "operation_id": self.operation_id,
            "confirmation_code": self.confirmation_code,
            "room_id": self.room_id,
            "expected_fingerprint": self.expected_fingerprint,
            "draft_sha256": self.text_hash,
            "created_at": self.created_at,
            "expires_at": self.expires_at,
            "status": self.status,
        }) else {
            unreachable!("json! object literal")
        };
        public
    }
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    left.len() == right.len()
        && left
            .bytes()
            .zip(right.bytes())
            .fold(0, |difference, (a, b)| difference | (a ^ b))
            == 0
}

pub struct OperationStore {
    ttl_seconds: f64,
    operations: HashMap<String, PreparedOperation>,
    idempotency: HashMap<String, String>,
}

impl OperationStore {
    pub fn new(ttl_seconds: f64) -> Self {
        Self {
            ttl_seconds,
            operations: HashMap::new(),
            idempotency: HashMap::new(),
        }
    }

    fn purge(&mut self) {
        let now = unix_time();
        let idempotency = &mut self.idempotency;
        self.operations.retain(|_, operation| {
            let expired = operation.expires_at < now && operation.status == "prepared";
            if expired {
                idempotency.remove(&operation.idempotency_hash);
            }
            !expired
        });
    }

    pub fn prepare(
        &mut self,
        room_id: &str,
        expected_fingerprint: &str,
        text: &str,
        idempotency_key: &str,
    ) -> Result<&PreparedOperation> {
        self.purge();
        let idempotency_hash = opaque_hash(idempotency_key);
        let operation_id = match self.idempotency.get(&idempotency_hash) {
            Some(existing) => existing.clone(),
            None => {
                let mut random = [0u8; 24];
                getrandom::fill(&mut random)?;
                let operation_id = URL_SAFE_NO_PAD.encode(random);
                let text_hash = text_hash(text);
                let now = unix_time();
                let operation = PreparedOperation {
                    confirmation_code: opaque_hash(&format!("{operation_id}:{text_hash}"))[..8]
                        .to_uppercase(),
                    operation_id: operation_id.clone(),
                    room_id: room_id.to_owned(),
                    expected_fingerprint: expected_fingerprint.to_owned(),
                    text: text.to_owned(),
                    text_hash,
                    idempotency_hash: idempotency_hash.clone(),
                    created_at: now,
                    expires_at: now + self.ttl_seconds,
                    status: "prepared",
                };
                self.operations.insert(operation_id.clone(), operation);
                self.idempotency
                    .insert(idempotency_hash, operation_id.clone());
                operation_id
            }
        };
        Ok(&self.operations[&operation_id])
    }

    pub fn require_for_commit(
        &mut self,
        operation_id: &str,
        confirmation_code: &str,
    ) -> Result<PreparedOperation> {
        let operation = self.operations.get_mut(operation_id).ok_or_else(|| {
            Error::new(
                "operation_not_found",
                "Prepared operation was not found or expired",
            )
        })?;
        if operation.expires_at < unix_time() {
            operation.status = "expired";
            return Err(Error::new(
                "operation_expired",
                "Prepared operation has expired",
            ));
        }
        if !["prepared", "sent_verified", "sent_unverified"].contains(&operation.status) {
            return Err(Error::new(
                "operation_not_pending",
                "Prepared operation is no longer pending",
            ));
        }
        if !constant_time_eq(
            &operation.confirmation_code,
            &confirmation_code.to_uppercase(),
        ) {
            return Err(Error::new(
                "confirmation_mismatch",
                "Confirmation code does not match the draft",
            ));
        }
        Ok(operation.clone())
    }

    pub fn mark(&mut self, operation_id: &str, status: &'static str) {
        if let Some(operation) = self.operations.get_mut(operation_id) {
            operation.status = status;
        }
    }

    pub fn status(&mut self, operation_id: &str) -> Result<Map<String, Value>> {
        let operation = self
            .operations
            .get_mut(operation_id)
            .ok_or_else(|| Error::new("operation_not_found", "Prepared operation was not found"))?;
        if operation.expires_at < unix_time() && operation.status == "prepared" {
            operation.status = "expired";
        }
        Ok(operation.public())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_or_mismatched_operations_cannot_be_committed() {
        let mut store = OperationStore::new(60.0);
        let operation = store.prepare("room", "f", "초안", "key").unwrap().clone();
        assert_eq!(operation.operation_id.len(), 32);
        assert_eq!(
            store
                .require_for_commit(&operation.operation_id, "WRONG")
                .unwrap_err()
                .code(),
            "confirmation_mismatch"
        );
        let lowercase = operation.confirmation_code.to_lowercase();
        assert!(
            store
                .require_for_commit(&operation.operation_id, &lowercase)
                .is_ok()
        );

        let mut store = OperationStore::new(-1.0);
        let expired = store.prepare("room", "f", "초안", "key").unwrap().clone();
        assert_eq!(
            store
                .require_for_commit(&expired.operation_id, &expired.confirmation_code)
                .unwrap_err()
                .code(),
            "operation_expired"
        );
    }

    #[test]
    fn same_idempotency_key_returns_the_same_operation() {
        let mut store = OperationStore::new(60.0);
        let first = store.prepare("room", "f", "초안", "key").unwrap().clone();
        let second = store.prepare("room", "f", "초안", "key").unwrap();
        assert_eq!(first.operation_id, second.operation_id);
    }
}
