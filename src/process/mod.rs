pub mod ai;
pub mod bash;
pub mod execute;
pub(crate) mod group;
pub mod input;
pub mod process_view;

pub use ai::{find_program, image_media_type};
pub use execute::{
    apply_requested_action, check_requested_action, execute_action, execute_action_with_animation,
    output_processed, run_requested_action, select_requested_action, ProcessOutcome,
    ProcessingFailed, PROCESSING_FAILED_EXIT,
};
