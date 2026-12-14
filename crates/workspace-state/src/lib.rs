//! GUI-independent sidebar state: projects, threads, conversation families and their
//! persistence.
//!
//! The core's workspace service (`workbench-host`) and its tests share this crate, so there is one definition of what a
//! family or a lineage means. Nothing here draws, spawns or holds a handle
//! to a runtime, a database or a window.

mod errors;
mod family;
mod lane;
pub mod lane_management;
mod layout;
mod lineage;
mod persist;
mod project;
mod sidebar;
pub mod store;
mod thread;

pub use errors::{ProjectError, SidebarError, ThreadError};
pub use family::{FamilyState, FamilyUnresolved, MigrationReport, ResolvedState};
pub use lane::{LaneCloseArchive, LaneLink, LanePolicy};
pub use layout::{
    Arranged, CategoryEdit, LayoutEdit, LayoutError, LayoutSlot, MAX_CATEGORY_ID_BYTES,
    MAX_CATEGORY_NAME_BYTES, ProjectCategory, ProjectLayout,
};
pub use lineage::{
    LineageIndex, display_parent, normalize_versions, point_versions, show_version, version_root,
    visible_version,
};
pub use persist::{
    load_sidebar, load_sidebar_report, save_sidebar, sidebar_from_json, sidebar_from_json_report,
    sidebar_to_json,
};
pub use project::{AllowedDirectory, Membership, ProjectId, ProjectRecord, TrustState};
pub use sidebar::{SIDEBAR_SCHEMA_VERSION, SidebarState};
pub use store::{SidebarDocument, SidebarLock, SidebarStore, StoreError};
pub use thread::{
    DaybreakAccess, ForkPoint, LineageKind, ModelPreference, ModelSpeed, ReviewMode, ReviewOrigin,
    ReviewValue, SetupThreadBinding, ThreadChatRole, ThreadId, ThreadLineage, ThreadRecord,
    ThreadReview, ThreadRunPhase, ThreadState,
};
