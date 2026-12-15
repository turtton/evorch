//! Layout features that prevent an offscreen message from being replaced by space.

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Observations {
    pub horizontal_scroll: u64,
    pub clipped_code: u64,
    pub tables: u64,
    pub images: u64,
}

fn id() -> egui::Id {
    egui::Id::unique("evorch.markdown.layout-observations")
}

impl Observations {
    pub(crate) fn read(ctx: &egui::Context) -> Self {
        ctx.data(|data| data.get_temp(id()).unwrap_or_default())
    }
}

pub(super) fn horizontal_scroll(ctx: &egui::Context) {
    ctx.data_mut(|data| {
        let observed = data.get_temp_mut_or_default::<Observations>(id());
        observed.horizontal_scroll += 1;
    });
}

pub(super) fn images(ctx: &egui::Context) {
    ctx.data_mut(|data| {
        let observed = data.get_temp_mut_or_default::<Observations>(id());
        observed.images += 1;
    });
}

pub(super) fn clipped_code(ctx: &egui::Context) {
    ctx.data_mut(|data| {
        let observed = data.get_temp_mut_or_default::<Observations>(id());
        observed.clipped_code += 1;
    });
}

pub(super) fn table(ctx: &egui::Context) {
    ctx.data_mut(|data| {
        let observed = data.get_temp_mut_or_default::<Observations>(id());
        observed.tables += 1;
    });
}
