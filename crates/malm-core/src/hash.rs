//! Deterministic `blake3` hashing for environment cache keys.

/// Computes a deterministic lowercase hex `blake3` digest over labeled byte slices.
pub fn compute_env_key(parts: &[(&str, &[u8])]) -> String {
    let mut hasher = blake3::Hasher::new();
    for (label, bytes) in parts {
        let label_len = u64::try_from(label.len()).unwrap_or(u64::MAX);
        hasher.update(&label_len.to_le_bytes());
        hasher.update(label.as_bytes());
        let data_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        hasher.update(&data_len.to_le_bytes());
        hasher.update(bytes);
    }
    hasher.finalize().to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::compute_env_key;

    #[test]
    fn key_is_deterministic_and_sensitive_to_boundaries() {
        let a = compute_env_key(&[("a", b"bc"), ("d", b"ef")]);
        let b = compute_env_key(&[("a", b"bc"), ("d", b"ef")]);
        let c = compute_env_key(&[("ab", b"c"), ("d", b"ef")]);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 64);
    }
}
