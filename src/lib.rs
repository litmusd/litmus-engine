pub mod action;
pub mod control;
pub mod ipc;
pub mod nav;
pub mod operation;
pub mod reflex;
pub mod vision;

// Temporary bridge while downstream modules migrate to operation.
#[doc(hidden)]
pub mod skill {
    pub use crate::operation::*;
    pub use crate::operation::{
        Operation as Skill, OperationContext as SkillContext, OperationFailure as SkillFailure,
        OperationRejection as SkillRejection, OperationStatus as SkillStatus,
    };
}
