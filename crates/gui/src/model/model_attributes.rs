//! Which speeds and Daybreak programs one model can be given, from what the core says the
//! profile's adapter can carry ([`AttributeReach`]) and what the provider's model list says of
//! the model ([`ModelCapabilities`]). The Routing rows and the chat's model picker both draw
//! from this; neither looks at a provider or model name.
//!
//! Standard and off are always offered. A value the adapter cannot carry is not listed at all
//! (the core refuses it as a configuration error). A value it can carry is offered only when
//! something establishes it: the model list for a Codex subscription's catalog values and for
//! the `fast` tier of OpenCode Go and Neuralwatt (whose adapters can send the tier, but whose
//! models are not all served fast), the adapter itself for the `fast` tier of any other
//! non-catalog adapter, except a Custom provider's, which its settings must turn on. Otherwise it
//! is listed as not offered (the list says so), unconfirmed (the list was not read, was silent or
//! unreadable) or not enabled (a Custom provider's settings); none is offered for a new choice,
//! but a value already saved is kept and shown with it.

use workbench_protocol::model_attributes::{AttributeReach, DaybreakAccess, ModelSpeed};
use workbench_protocol::namespaces::settings::{CapabilityState, ModelCapabilities, ProviderKind};

/// Whether one value can be chosen for a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    Offered,
    /// The model list says the model does not offer it.
    NotOffered,
    /// Nothing establishes it.
    Unconfirmed,
    /// The provider's settings have not turned it on (a Custom provider's Fast).
    NotEnabled,
}

impl Offer {
    fn of(state: Option<CapabilityState>) -> Self {
        match state {
            Some(CapabilityState::Supported) => Self::Offered,
            Some(CapabilityState::Unsupported) => Self::NotOffered,
            Some(CapabilityState::Unknown) | None => Self::Unconfirmed,
        }
    }

    /// Why a value with this offer cannot be chosen, for a tooltip or a note.
    pub fn reason(self) -> Option<&'static str> {
        match self {
            Self::Offered => None,
            Self::NotOffered => Some("The model list says this model does not offer it"),
            Self::Unconfirmed => Some("Not confirmed by the model list"),
            Self::NotEnabled => Some("Not enabled in this provider's settings"),
        }
    }
}

/// The values of one attribute a model is listed with, in their natural order, the default
/// first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Axis<T> {
    pub values: Vec<(T, Offer)>,
}

impl<T: Copy + PartialEq> Axis<T> {
    pub fn offer(&self, value: T) -> Option<Offer> {
        self.values
            .iter()
            .find(|(listed, _)| *listed == value)
            .map(|(_, offer)| *offer)
    }

    /// Whether `value` may be chosen anew.
    pub fn offers(&self, value: T) -> bool {
        self.offer(value) == Some(Offer::Offered)
    }

    /// Every value listed, with `kept` added (with no offer) when the adapter cannot carry it.
    pub fn choices_with_all(&self, kept: T) -> Vec<(T, Option<Offer>)> {
        let mut choices: Vec<(T, Option<Offer>)> = self
            .values
            .iter()
            .map(|(value, offer)| (*value, Some(*offer)))
            .collect();
        if !choices.iter().any(|(value, _)| *value == kept) {
            choices.push((kept, None));
        }
        choices
    }

    /// Whether there is a value to choose between: one besides `kept` that may be chosen
    /// anew, or a `kept` that is not the one every model has (a saved value is never hidden).
    pub fn has_choice(&self, kept: T) -> bool {
        self.choices(kept).len() > 1
    }

    /// The values that may be chosen, with `kept` added (with its offer, which may be none when
    /// the adapter cannot carry it) when it is not one of them: a saved value is never dropped.
    pub fn choices(&self, kept: T) -> Vec<(T, Option<Offer>)> {
        let mut choices: Vec<(T, Option<Offer>)> = self
            .values
            .iter()
            .filter(|(value, offer)| *offer == Offer::Offered || *value == kept)
            .map(|(value, offer)| (*value, Some(*offer)))
            .collect();
        if !choices.iter().any(|(value, _)| *value == kept) {
            choices.push((kept, None));
        }
        choices
    }
}

/// The speeds and Daybreak programs one model is listed with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeOptions {
    pub speed: Axis<ModelSpeed>,
    pub daybreak: Axis<DaybreakAccess>,
}

impl Default for AttributeOptions {
    /// Nothing but standard and off: an adapter that carries no attribute.
    fn default() -> Self {
        Self::of(AttributeReach::default(), None, None)
    }
}

impl AttributeOptions {
    /// The options of a model whose adapter carries `reach` and whose model list entry is
    /// `details` (`None`: not read, or the model is not in it). `kind` is the provider the
    /// profile is of (`None`: not known), the one thing besides the model list that decides
    /// whether `fast` is established.
    pub fn of(
        reach: AttributeReach,
        kind: Option<ProviderKind>,
        details: Option<&ModelCapabilities>,
    ) -> Self {
        let catalog =
            |state: fn(&ModelCapabilities) -> CapabilityState| Offer::of(details.map(state));
        let mut speed = vec![(ModelSpeed::Standard, Offer::Offered)];
        if reach.catalog {
            speed.push((ModelSpeed::Fast, catalog(|d| d.fast)));
            speed.push((ModelSpeed::Ultrafast, catalog(|d| d.ultrafast)));
        } else if reach.fast {
            if matches!(
                kind,
                Some(ProviderKind::OpencodeGo | ProviderKind::Neuralwatt)
            ) {
                // These adapters can send the tier, but only some of their models are served
                // fast: only the model's own list entry establishes it.
                speed.push((ModelSpeed::Fast, catalog(|d| d.fast)));
            } else if reach.fast_not_enabled {
                // A Custom provider whose settings have not turned Fast on: a saved Fast is kept.
                speed.push((ModelSpeed::Fast, Offer::NotEnabled));
            } else {
                // An adapter that sends a service tier but has no catalog: fast is what it sends.
                speed.push((ModelSpeed::Fast, Offer::Offered));
            }
        }
        let mut daybreak = vec![(DaybreakAccess::Off, Offer::Offered)];
        if reach.catalog {
            daybreak.push((DaybreakAccess::Blue, catalog(|d| d.daybreak_blue)));
            daybreak.push((DaybreakAccess::Red, catalog(|d| d.daybreak_red)));
        }
        Self {
            speed: Axis { values: speed },
            daybreak: Axis { values: daybreak },
        }
    }
}

pub fn speed_label(speed: ModelSpeed) -> &'static str {
    match speed {
        ModelSpeed::Standard => "Standard",
        ModelSpeed::Fast => "Fast",
        ModelSpeed::Ultrafast => "Ultrafast",
    }
}

pub fn daybreak_label(daybreak: DaybreakAccess) -> &'static str {
    match daybreak {
        DaybreakAccess::Off => "Off",
        DaybreakAccess::Blue => "Blue",
        DaybreakAccess::Red => "Red",
    }
}

/// The attributes a selection sends besides its model, as a label shows them: nothing for
/// standard and off.
pub fn attributes_label(speed: ModelSpeed, daybreak: DaybreakAccess) -> Option<String> {
    let parts: Vec<String> = [
        (!speed.is_default()).then(|| speed_label(speed).to_owned()),
        (!daybreak.is_default()).then(|| format!("Daybreak {}", daybreak_label(daybreak))),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn details(fast: CapabilityState, blue: CapabilityState) -> ModelCapabilities {
        ModelCapabilities {
            id: "m".into(),
            display_name: None,
            reasoning_efforts: vec![],
            default_reasoning_effort: None,
            fast,
            ultrafast: CapabilityState::Unsupported,
            daybreak_blue: blue,
            daybreak_red: CapabilityState::Unknown,
        }
    }

    const CODEX: AttributeReach = AttributeReach {
        fast: true,
        catalog: true,
        fast_not_enabled: false,
    };

    // Given: each kind of adapter, and a Codex model the list says three things of
    // Then: what is listed follows the adapter, what is offered follows the list, and standard
    //       and off are always offered
    #[test]
    fn options_follow_the_adapter_and_the_model_list() {
        let none = AttributeOptions::of(AttributeReach::default(), None, None);
        assert!(!none.speed.has_choice(ModelSpeed::Standard));
        assert!(!none.daybreak.has_choice(DaybreakAccess::Off));
        assert!(none.speed.has_choice(ModelSpeed::Fast));
        let tier = AttributeOptions::of(
            AttributeReach {
                fast: true,
                catalog: false,
                fast_not_enabled: false,
            },
            Some(ProviderKind::Openai),
            None,
        );
        assert_eq!(
            tier.speed.values,
            vec![
                (ModelSpeed::Standard, Offer::Offered),
                (ModelSpeed::Fast, Offer::Offered)
            ]
        );
        assert_eq!(tier.daybreak.values.len(), 1);
        let unread = AttributeOptions::of(CODEX, Some(ProviderKind::OpenaiCodex), None);
        assert_eq!(
            unread.speed.offer(ModelSpeed::Fast),
            Some(Offer::Unconfirmed)
        );
        assert!(unread.daybreak.offers(DaybreakAccess::Off));
        let codex = AttributeOptions::of(
            CODEX,
            Some(ProviderKind::OpenaiCodex),
            Some(&details(
                CapabilityState::Supported,
                CapabilityState::Unknown,
            )),
        );
        assert!(codex.speed.offers(ModelSpeed::Fast));
        assert_eq!(
            codex.speed.offer(ModelSpeed::Ultrafast),
            Some(Offer::NotOffered)
        );
        assert_eq!(
            codex.daybreak.offer(DaybreakAccess::Blue),
            Some(Offer::Unconfirmed)
        );
    }

    // Given: a saved value the model does not offer, or the adapter cannot carry
    // Then: it stays among the choices, after the offered ones
    #[test]
    fn a_saved_value_is_never_dropped_from_the_choices() {
        let codex = AttributeOptions::of(
            CODEX,
            Some(ProviderKind::OpenaiCodex),
            Some(&details(
                CapabilityState::Unsupported,
                CapabilityState::Supported,
            )),
        );
        assert_eq!(
            codex.speed.choices(ModelSpeed::Fast),
            vec![
                (ModelSpeed::Standard, Some(Offer::Offered)),
                (ModelSpeed::Fast, Some(Offer::NotOffered))
            ]
        );
        let none = AttributeOptions::default();
        assert_eq!(
            none.daybreak.choices(DaybreakAccess::Red),
            vec![
                (DaybreakAccess::Off, Some(Offer::Offered)),
                (DaybreakAccess::Red, None)
            ]
        );
    }

    // Given: the adapters of OpenCode Go and Neuralwatt, which can send a service tier, and
    //        other non-catalog providers that can
    // Then: Fast is offered for the former only when the model's own list entry says it is
    //       supported; for the others the adapter itself is the ground, as before
    #[test]
    fn fast_of_opencode_go_and_neuralwatt_needs_the_model_list() {
        const TIER: AttributeReach = AttributeReach {
            fast: true,
            catalog: false,
            fast_not_enabled: false,
        };
        for kind in [ProviderKind::OpencodeGo, ProviderKind::Neuralwatt] {
            let fast = |details: Option<&ModelCapabilities>| {
                AttributeOptions::of(TIER, Some(kind), details).speed
            };
            let entry = |state| details(state, CapabilityState::Unknown);
            assert_eq!(
                fast(None).offer(ModelSpeed::Fast),
                Some(Offer::Unconfirmed),
                "{kind:?}: not listed"
            );
            assert_eq!(
                fast(Some(&entry(CapabilityState::Unknown))).offer(ModelSpeed::Fast),
                Some(Offer::Unconfirmed),
                "{kind:?}: unknown"
            );
            assert_eq!(
                fast(Some(&entry(CapabilityState::Unsupported))).offer(ModelSpeed::Fast),
                Some(Offer::NotOffered),
                "{kind:?}: unsupported"
            );
            assert!(
                fast(Some(&entry(CapabilityState::Supported))).offers(ModelSpeed::Fast),
                "{kind:?}: supported"
            );
            assert!(
                !fast(None).has_choice(ModelSpeed::Standard),
                "{kind:?}: no speed to choose when fast is not established"
            );
            assert!(
                fast(None).has_choice(ModelSpeed::Fast),
                "{kind:?}: a saved fast stays visible"
            );
            let none = AttributeOptions::of(AttributeReach::default(), Some(kind), None);
            assert_eq!(none.speed.offer(ModelSpeed::Fast), None, "{kind:?}");
        }
        for kind in [
            ProviderKind::Openai,
            ProviderKind::OpenaiCompatible,
            ProviderKind::Openrouter,
        ] {
            assert!(
                AttributeOptions::of(TIER, Some(kind), None)
                    .speed
                    .offers(ModelSpeed::Fast),
                "{kind:?}"
            );
        }
        assert!(
            AttributeOptions::of(TIER, None, None)
                .speed
                .offers(ModelSpeed::Fast)
        );
    }

    // Given: a Custom provider whose adapter can send the tier but whose settings have not turned
    //        Fast on
    // Then: Fast is not offered for a new choice and nothing else is to choose, yet a saved Fast is
    //       kept among the choices, marked as not enabled; turning it on offers Fast again
    #[test]
    fn fast_a_custom_profile_has_not_enabled_is_kept_but_not_offered() {
        let off = AttributeOptions::of(
            AttributeReach {
                fast: true,
                catalog: false,
                fast_not_enabled: true,
            },
            Some(ProviderKind::OpenaiCompatible),
            None,
        );
        assert_eq!(off.speed.offer(ModelSpeed::Fast), Some(Offer::NotEnabled));
        assert!(!off.speed.offers(ModelSpeed::Fast));
        assert!(!off.speed.has_choice(ModelSpeed::Standard));
        assert!(off.speed.has_choice(ModelSpeed::Fast));
        assert_eq!(
            off.speed.choices(ModelSpeed::Fast),
            vec![
                (ModelSpeed::Standard, Some(Offer::Offered)),
                (ModelSpeed::Fast, Some(Offer::NotEnabled))
            ]
        );
        assert_eq!(
            Offer::NotEnabled.reason(),
            Some("Not enabled in this provider's settings")
        );

        let on = AttributeOptions::of(
            AttributeReach {
                fast: true,
                catalog: false,
                fast_not_enabled: false,
            },
            Some(ProviderKind::OpenaiCompatible),
            None,
        );
        assert!(on.speed.offers(ModelSpeed::Fast));
        assert!(on.speed.has_choice(ModelSpeed::Standard));
    }

    #[test]
    fn labels_name_only_what_is_not_the_default() {
        assert_eq!(
            attributes_label(ModelSpeed::Standard, DaybreakAccess::Off),
            None
        );
        assert_eq!(
            attributes_label(ModelSpeed::Fast, DaybreakAccess::Blue).as_deref(),
            Some("Fast · Daybreak Blue")
        );
    }
}
