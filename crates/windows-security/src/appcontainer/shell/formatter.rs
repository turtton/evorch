//! A fixed MSVC formatter and its one non-system import from the same
//! 1.99.0 toolchain. The LLVM driver is not resolved from the working tree.
use super::{
    super::stage,
    helper::{Access, Component},
    *,
};
use crate::{denied, identity, installation};
use std::path::Path;

pub(in crate::appcontainer) fn pin(
    stage: &stage::Stage,
    directory: &Path,
    workspace: (u64, u64),
    check: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<Image> {
    let source = installation::Directory::pin(directory)?;
    let cursor = relative::enumeration_cursor(source.handle())?;
    let names = relative::enumerate_checked(&cursor, 3, check)?;
    if names.len() != 2 {
        return Err(denied());
    }
    let mut rows = include_str!("../../../formatter-tools.txt").lines();
    let mut component = |executable: bool| -> io::Result<Component<'static>> {
        check()?;
        let mut row = rows.next().ok_or_else(denied)?.split_whitespace();
        let name = row.next().ok_or_else(denied)?;
        let budget: u64 = row.next().and_then(|n| n.parse().ok()).ok_or_else(denied)?;
        let digest = row.next().ok_or_else(denied)?;
        if row.next().is_some() || !names.iter().any(|file| file == name) {
            return Err(denied());
        }
        let path = directory.join(name);
        let file = if executable {
            Image::pin_source(&path, workspace, check)?
        } else {
            let file = relative::open_source(source.handle(), Path::new(name))?;
            identity(&file)?;
            crate::validate_library(&path)?;
            file
        };
        if file.metadata()?.len() != budget {
            return Err(denied());
        }
        Ok(Component {
            access: Access::Image,
            name,
            file,
            budget,
            digest: Some(digest),
        })
    };
    let files = vec![component(true)?, component(false)?];
    if rows.next().is_some() {
        return Err(denied());
    }
    Image::install_bundle(stage, Some("formatter"), files, check)
}
