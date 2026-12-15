use serde::Serialize;

pub(crate) fn json(value: &impl Serialize) -> Result<(Vec<u8>, String), serde_json::Error> {
    let bytes = serde_json::to_vec(value)?;
    let digest = crate::dependency::sha256_hex(&bytes);
    Ok((bytes, digest))
}
