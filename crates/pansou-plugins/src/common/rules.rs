use super::PluginError;
use pansou_core::Record;

pub(crate) fn valid_header(value: &str) -> bool {
    !value.trim().is_empty() && value.bytes().all(|b| matches!(b, b' '..=b'~'))
}

pub(crate) fn valid_target(base: &url::Url, url: &url::Url) -> bool {
    base.origin() == url.origin()
        && [base, url].iter().all(|u| {
            u.has_host()
                && u.username().is_empty()
                && u.password().is_none()
                && u.fragment().is_none()
        })
}

pub(crate) fn compare_fixture(
    results: Vec<Record>,
    expected: serde_json::Value,
) -> Result<(), PluginError> {
    // Replay compares the original Go records, including zero timestamps, before HTTP formatting.
    let expected = serde_json::from_value::<Vec<Record>>(expected)?;
    if results != expected {
        return Err(PluginError::Invalid);
    }
    Ok(())
}
