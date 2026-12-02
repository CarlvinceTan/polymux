use rusqlite::types::ValueRef;

pub(crate) fn scan_int(value: ValueRef<'_>) -> Option<i64> {
    match value {
        ValueRef::Integer(value) => Some(value),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            std::str::from_utf8(bytes).ok()?.parse().ok()
        }
        // Go scans a REAL through its shortest %g spelling (exponents at 1e6).
        ValueRef::Real(value) if value.fract() == 0.0 && value.abs() < 1e6 => Some(value as i64),
        _ => None,
    }
}
