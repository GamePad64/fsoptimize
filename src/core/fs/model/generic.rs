//! The generic-punch model: every filesystem that answers the empirical
//! probe affirmatively can punch holes through the platform primitives
//! (spec §3; sparse stays probe-first — see plan Global Constraints).

pub struct GenericPunch;

impl super::SparseFs for GenericPunch {
    fn route(&self) -> Option<super::SparseRoute> {
        Some(super::SparseRoute::PunchHole)
    }
    fn alignment(&self, path: &std::path::Path) -> std::io::Result<u64> {
        crate::core::fs::os::fs_block_size(path).map(u64::from)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn generic_punch_reports_punch_hole_route() {
        use super::super::SparseFs;
        let g = super::GenericPunch;
        assert!(matches!(
            g.route(),
            Some(crate::core::fs::model::SparseRoute::PunchHole)
        ));
    }
}
