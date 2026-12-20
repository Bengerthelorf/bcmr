mod directories;
mod exec;
mod file_copy;
mod overwrite;
mod pipeline_batch;
mod plan;
mod symlinks;

pub use exec::execute_plan;
pub use overwrite::FileToOverwrite;
pub(crate) use overwrite::{OverwriteApproval, SelectedSources};
pub use pipeline_batch::pipeline_copy;
#[cfg(any(windows, test))]
pub(crate) use plan::windows_symlink_kind_from_attributes;
pub(crate) use plan::{
    copies_directory_contents, is_dst_self_or_under_src, refuse_same_file_copy, SymlinkKind,
};
pub use plan::{dry_run_plan, plan_copy, plan_copy_exact};
pub(crate) use symlinks::create_symlink_replacing;

pub(crate) use exec::{preserve_staging_attributes, verify_copy};
#[cfg(test)]
pub(crate) use file_copy::create_staging;
#[cfg(unix)]
pub(crate) use file_copy::destination_parent;
#[cfg(feature = "test-support")]
pub(crate) use file_copy::inject_destination_change;
pub(crate) use file_copy::{
    revalidate_source_snapshot, validate_direct_destination, AtomicStaging, CommitPolicy,
    DestinationObservation,
};

pub(crate) fn validate_layout(
    command: &crate::cli::Commands,
) -> Result<(), crate::core::error::BcmrError> {
    file_copy::CopyFileOptions::from_cli(command, command.get_test_mode())
        .validate_reflink_compatibility()
}
