//! Hand the verified private page to the registered Windows HTML handler.
use super::{Future, OwnedFd, Pin, Portal};
pub(super) use renderer_ipc::windows::prepare_external_page as prepare;
struct Desktop;
pub(super) fn system() -> Box<dyn Portal> {
    Box::new(Desktop)
}
impl Portal for Desktop {
    fn open_file(
        &mut self,
        file: OwnedFd,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + '_>> {
        Box::pin(async move { file.open().map_err(|error| error.to_string()) })
    }
}
