//! SKILL.md ローダ中核 (issue #53)。
//!
//! PR#48 の area module 規約に従い、サブモジュールは非公開とし、公開 API は
//! このモジュールから re-export する。frontmatter の分割・解析・agentskills
//! 仕様に基づく検証に加え、skill ディレクトリの発見とメタデータレジストリを
//! 提供する。

mod attachments;
mod builtin;
pub(crate) use builtin::setup_body;
mod discovery;
mod frontmatter;
mod registry;
mod resource;

pub use attachments::append_skill_attachment;
pub(crate) use discovery::repo_skill_dirs;
pub use discovery::{
    build_standard_registry, default_skill_dirs, default_skill_dirs_with_user_config,
    discover_skills, discover_with_builtin,
};
pub use frontmatter::{
    SkillFrontmatter, SkillValidationError, parse_and_validate, read_frontmatter_prefix,
    split_frontmatter,
};
pub(crate) use registry::render_skill_fence;
pub use registry::{
    SkillDiagnostic, SkillEntry, SkillLoadError, SkillRegistry, SkillScope, SkillSource,
    render_skills_section,
};
pub use resource::{SkillResourceError, read_skill_resource};
