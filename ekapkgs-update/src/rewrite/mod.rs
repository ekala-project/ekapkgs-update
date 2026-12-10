//! Nix file rewriting utilities using AST validation and text manipulation
//!
//! Public functions in this module return [`RewriteError`] so callers can
//! discriminate failure modes (notably [`RewriteError::NotFound`]) without
//! string-matching on error messages.

mod attributes;
mod error;
mod fetch_pypi;
mod github_repo;
mod maintainers;
mod patches;
mod rev_fixup;
pub(crate) mod rev_update;
mod teams;
mod variants;

#[cfg(test)]
mod tests_attributes;
#[cfg(test)]
mod tests_fetch_pypi;
#[cfg(test)]
mod tests_github_repo;
#[cfg(test)]
mod tests_maintainers;
#[cfg(test)]
mod tests_patches;
#[cfg(test)]
mod tests_rev;
#[cfg(test)]
mod tests_rev_fixup;
#[cfg(test)]
mod tests_teams;
#[cfg(test)]
mod tests_variants;

pub use attributes::find_and_update_attr;
pub use fetch_pypi::{update_fetch_pypi_sdist, update_fetch_pypi_wheel};
pub use github_repo::{GithubRepo, relocate_github_repo};
// `RewriteError` is intentionally kept private to the `rewrite` module: callers
// don't need to name the type — they reach `is_not_found()` (and `Display`)
// via method resolution on the `Err` half of the public functions' return
// type. Tests in `rewrite/tests.rs` use `super::*` to access the type.
pub use maintainers::replace_maintainers_with_empty;
pub use patches::{is_patches_array_empty, remove_patch, remove_patches_attribute};
pub use rev_fixup::{
    align_ref_with_tag, is_single_ref_from, needs_final_attrs_conversion, try_fixup_stale_rev,
};
pub use rev_update::try_update_rev_attr;
pub use teams::replace_teams_with_empty;
pub use variants::{add_variant_entry, clone_variant_entry, update_variant_attr};
