//! Conversions of the speed and Daybreak of a model selection between the wire protocol,
//! the saved sidebar state and the runtime's configuration types.
//!
//! The three enums are the same closed set; each lives where its layer persists or
//! transmits it. Every conversion is exhaustive, so a new value cannot be dropped silently.

use workbench_protocol::model_attributes as wire;

pub(crate) fn speed_from_wire(speed: wire::ModelSpeed) -> config::ModelSpeed {
    match speed {
        wire::ModelSpeed::Standard => config::ModelSpeed::Standard,
        wire::ModelSpeed::Fast => config::ModelSpeed::Fast,
        wire::ModelSpeed::Ultrafast => config::ModelSpeed::Ultrafast,
    }
}

pub(crate) fn speed_to_wire(speed: config::ModelSpeed) -> wire::ModelSpeed {
    match speed {
        config::ModelSpeed::Standard => wire::ModelSpeed::Standard,
        config::ModelSpeed::Fast => wire::ModelSpeed::Fast,
        config::ModelSpeed::Ultrafast => wire::ModelSpeed::Ultrafast,
    }
}

pub(crate) fn daybreak_from_wire(daybreak: wire::DaybreakAccess) -> config::DaybreakAccess {
    match daybreak {
        wire::DaybreakAccess::Off => config::DaybreakAccess::Off,
        wire::DaybreakAccess::Blue => config::DaybreakAccess::Blue,
        wire::DaybreakAccess::Red => config::DaybreakAccess::Red,
    }
}

pub(crate) fn daybreak_to_wire(daybreak: config::DaybreakAccess) -> wire::DaybreakAccess {
    match daybreak {
        config::DaybreakAccess::Off => wire::DaybreakAccess::Off,
        config::DaybreakAccess::Blue => wire::DaybreakAccess::Blue,
        config::DaybreakAccess::Red => wire::DaybreakAccess::Red,
    }
}

pub(crate) fn speed_wire_to_saved(speed: wire::ModelSpeed) -> workspace_state::ModelSpeed {
    speed_to_saved(speed_from_wire(speed))
}

pub(crate) fn daybreak_wire_to_saved(
    daybreak: wire::DaybreakAccess,
) -> workspace_state::DaybreakAccess {
    daybreak_to_saved(daybreak_from_wire(daybreak))
}

pub(crate) fn speed_saved_to_wire(speed: workspace_state::ModelSpeed) -> wire::ModelSpeed {
    speed_to_wire(speed_from_saved(speed))
}

pub(crate) fn daybreak_saved_to_wire(
    daybreak: workspace_state::DaybreakAccess,
) -> wire::DaybreakAccess {
    daybreak_to_wire(daybreak_from_saved(daybreak))
}

pub(crate) fn speed_from_saved(speed: workspace_state::ModelSpeed) -> config::ModelSpeed {
    match speed {
        workspace_state::ModelSpeed::Standard => config::ModelSpeed::Standard,
        workspace_state::ModelSpeed::Fast => config::ModelSpeed::Fast,
        workspace_state::ModelSpeed::Ultrafast => config::ModelSpeed::Ultrafast,
    }
}

pub(crate) fn speed_to_saved(speed: config::ModelSpeed) -> workspace_state::ModelSpeed {
    match speed {
        config::ModelSpeed::Standard => workspace_state::ModelSpeed::Standard,
        config::ModelSpeed::Fast => workspace_state::ModelSpeed::Fast,
        config::ModelSpeed::Ultrafast => workspace_state::ModelSpeed::Ultrafast,
    }
}

pub(crate) fn daybreak_from_saved(
    daybreak: workspace_state::DaybreakAccess,
) -> config::DaybreakAccess {
    match daybreak {
        workspace_state::DaybreakAccess::Off => config::DaybreakAccess::Off,
        workspace_state::DaybreakAccess::Blue => config::DaybreakAccess::Blue,
        workspace_state::DaybreakAccess::Red => config::DaybreakAccess::Red,
    }
}

pub(crate) fn daybreak_to_saved(
    daybreak: config::DaybreakAccess,
) -> workspace_state::DaybreakAccess {
    match daybreak {
        config::DaybreakAccess::Off => workspace_state::DaybreakAccess::Off,
        config::DaybreakAccess::Blue => workspace_state::DaybreakAccess::Blue,
        config::DaybreakAccess::Red => workspace_state::DaybreakAccess::Red,
    }
}

/// What a profile's adapter can carry, as the core judges it for its configuration check and
/// its pre-send check. `custom` is a Custom (`openai-compatible`) profile: its Fast is offered only
/// when `supports_fast` is on (a saved Fast is kept either way, and reported as not enabled).
pub(crate) fn reach(
    protocol: config::ApiProtocolConfig,
    custom: bool,
    supports_fast: bool,
) -> wire::AttributeReach {
    let fast = protocol.sends_service_tier();
    wire::AttributeReach {
        fast,
        catalog: protocol.sends_codex_attributes(),
        fast_not_enabled: fast && custom && !supports_fast,
    }
}
