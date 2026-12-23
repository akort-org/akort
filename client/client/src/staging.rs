use prost::Message;

/// Content digest for `StageBatch` payloads, formatted `fnv1a64:<16 hex>`.
pub fn digest(bytes: &[u8]) -> String {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let hash = bytes.iter().fold(OFFSET, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(PRIME)
    });
    format!("fnv1a64:{hash:016x}")
}

/// Encodes typed rows for a sealed batch as consecutive length-delimited messages.
pub fn encode_rows<M: Message>(rows: &[M]) -> Vec<u8> {
    let mut out = Vec::new();
    for row in rows {
        row.encode_length_delimited(&mut out)
            .expect("Vec<u8> grows without bound");
    }
    out
}

pub fn decode_rows<M: Message + Default>(mut bytes: &[u8]) -> Result<Vec<M>, prost::DecodeError> {
    let mut rows = Vec::new();
    while !bytes.is_empty() {
        rows.push(M::decode_length_delimited(&mut bytes)?);
    }
    Ok(rows)
}
