use crate::api::guard::AbandonedProbe;
use crate::httpd::ConnHandle;

pub fn left_before_work(_conn: &ConnHandle, _raw: &[u8]) -> bool {
    false
}

pub fn disconnect_probe(_conn: Option<&ConnHandle>) -> Option<AbandonedProbe> {
    None
}
