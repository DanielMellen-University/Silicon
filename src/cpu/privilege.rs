//! RV64 hart privilege state.

/// Current architectural privilege of a hart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Privilege {
    User = 0,
    Supervisor = 1,
    #[default]
    Machine = 3,
}
