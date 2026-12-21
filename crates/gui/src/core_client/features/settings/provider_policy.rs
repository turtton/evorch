//! Provider form classification, and the shared policy for UI, commands and reconciliation.
use super::*;
use workbench_protocol::namespaces::settings::{CredentialRef, ProviderInput, ProviderKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FormState<'a> {
    /// The write worked, but a snapshot that includes it has not arrived yet.
    Written,
    /// No trustworthy list, even if the snapshot supplies a revision or some rows.
    Unknown {
        has_form: bool,
        was_deleted: bool,
    },
    /// Deletion was observed; a later provider with the same name is not this one.
    Orphan,
    Empty,
    New {
        current: bool,
        edited: bool,
    },
    Saved {
        view: &'a ProviderView,
        draft: Option<Draft>,
    },
    /// Previously attached, but absent from a trustworthy list. Reconcile before using it.
    Gone {
        edited: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Draft {
    pub current: bool,
    pub edited: bool,
}

pub(super) struct ProviderState<'a> {
    pub form: FormState<'a>,
    pub list: Option<&'a SettingsSnapshot>,
}

pub(super) fn classify<'a>(
    snapshot: Option<&'a SettingsSnapshot>,
    form: Option<&ProviderForm>,
    selected: Option<&str>,
    waiting_for_write: bool,
    previous: Option<&SettingsSnapshot>,
) -> ProviderState<'a> {
    let list = snapshot.filter(|snapshot| snapshot.problem.is_none());
    let state = if waiting_for_write || form.is_some_and(|f| f.saved) {
        FormState::Written
    } else if let Some(list) = list {
        let find = |name: &str| list.providers.iter().find(|p| p.name == name);
        match form {
            Some(form) if form.deleted => FormState::Orphan,
            Some(form) => {
                let current = form.based_on.as_ref() == Some(&list.revision);
                match form.original.as_deref() {
                    None => FormState::New {
                        current,
                        edited: form.edited_from(&new_form(list, form.kind)),
                    },
                    Some(name) => match find(name) {
                        Some(view) => FormState::Saved {
                            view,
                            draft: Some(Draft {
                                current,
                                edited: differs(form, view),
                            }),
                        },
                        None => FormState::Gone {
                            // Never infer "unedited" from a failed read or from absence itself.
                            edited: previous
                                .filter(|old| old.problem.is_none())
                                .and_then(|old| old.providers.iter().find(|p| p.name == name))
                                .is_none_or(|view| differs(form, view)),
                        },
                    },
                }
            }
            None => selected
                .and_then(find)
                .map_or(FormState::Empty, |view| FormState::Saved {
                    view,
                    draft: None,
                }),
        }
    } else {
        FormState::Unknown {
            has_form: form.is_some(),
            was_deleted: form.is_some_and(|form| form.deleted),
        }
    };
    ProviderState { form: state, list }
}

fn differs(form: &ProviderForm, view: &ProviderView) -> bool {
    ProviderForm::from_view(view).is_none_or(|source| form.edited_from(&source))
}

pub(super) fn new_form(list: &SettingsSnapshot, kind: FormKind) -> ProviderForm {
    let mut form = ProviderForm::new(
        kind,
        new_provider_defaults(kind.new_provider(), &list.provider_templates, |name| {
            list.providers.iter().any(|p| p.name == name)
        }),
    );
    form.fresh = true;
    if kind.draft_sign_in().is_some() {
        // The models are listed by the sign-in: none of the template's is offered before it.
        form.models.clear();
        form.default_model.clear();
    }
    if kind.names_credential() {
        // A new API key provider stores a typed key under an account the core names on save.
        form.env_credential = false;
        form.account.clear();
    }
    form
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Operation<'a> {
    Save,
    SaveAndSignIn,
    Reopen,
    Fetch,
    FetchPanel,
    InvalidateFetch,
    KeepAsNew,
    Add,
    Duplicate,
    Select(&'a str),
    Discard,
    CloseWithoutConfirmation,
    Reconcile,
    Account,
    Delete,
    Edit,
    OpenConfigFile,
    RefreshCredentials,
}

/// What a fetch asked about: the saved connection of a provider, or the connection of a form
/// that is not saved. Model choices and quota display do not change that connection, so updating
/// them need not lose the results or their filter.
#[derive(Debug)]
pub(super) enum FetchTarget {
    Saved {
        name: String,
        kind: ProviderKind,
        base_url: String,
        credential: CredentialRef,
    },
    Draft(DraftTarget),
}

/// The connection of a form as a fetch before the save saw it. The key is not kept here, only
/// how often it was changed; the form it was made for is told by its serial.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct DraftTarget {
    serial: u64,
    kind: FormKind,
    api_format: ApiFormat,
    base_url: String,
    mode: Option<CredentialMode>,
    key_edits: u64,
}

impl DraftTarget {
    fn of(form: &ProviderForm) -> Self {
        Self {
            serial: form.serial,
            kind: form.kind,
            api_format: form.api_format,
            base_url: form.base_url.trim().to_owned(),
            mode: form.credential_mode(),
            key_edits: form.key_edits,
        }
    }
}

impl FetchTarget {
    pub(super) fn of(view: &ProviderView) -> Self {
        Self::Saved {
            name: view.name.clone(),
            kind: view.kind,
            base_url: view.base_url.clone(),
            credential: view.credential.clone(),
        }
    }

    pub(super) fn of_draft(form: &ProviderForm) -> Self {
        Self::Draft(DraftTarget::of(form))
    }

    pub(super) fn matches(&self, view: &ProviderView) -> bool {
        match self {
            Self::Saved {
                name,
                kind,
                base_url,
                credential,
            } => {
                *name == view.name
                    && *kind == view.kind
                    && *base_url == view.base_url
                    && *credential == view.credential
            }
            Self::Draft(_) => false,
        }
    }

    pub(super) fn matches_form(&self, form: &ProviderForm) -> bool {
        matches!(self, Self::Draft(target) if *target == DraftTarget::of(form))
    }
}

#[derive(Default)]
pub(super) struct Activity<'a> {
    pub busy: bool,
    pub saving_provider: bool,
    pub fetching: bool,
    pub fetch_target: Option<&'a FetchTarget>,
    pub can_start_login: bool,
    pub signing_in: bool,
    /// A sign-in made for the open form is being prepared or checked (not yet kept by the core).
    pub draft_signing: bool,
    pub auth_busy: bool,
    /// The Max concurrent requests field of the selected provider holds text that was not saved.
    pub limit_edited: bool,
}

pub(super) enum Decision {
    Deny,
    Allow,
    /// A pending save may itself explain the missing name (e.g. a rename).
    DeferGone,
    /// No write is authorized, but clicking Save may show the reason on the form.
    Invalid(String),
    Save(Box<ProviderInput>),
}

impl Decision {
    pub(super) fn allowed(&self) -> bool {
        matches!(self, Self::Allow | Self::Save(_))
    }
}

/// The connected Core owns the SDK's isolation boundary. A Windows desktop can
/// still use a subscription through a capable Core.
pub(super) fn offers_claude(list: &SettingsSnapshot) -> bool {
    list.provider_templates
        .iter()
        .any(|template| template.kind == ProviderKind::AnthropicSubscription)
}

impl<'a> ProviderState<'a> {
    pub(super) fn offers(&self, kind: FormKind) -> bool {
        kind != FormKind::ClaudeSubscription || self.list.is_some_and(offers_claude)
    }

    pub(super) fn unsupported(&self, form: Option<&ProviderForm>) -> bool {
        (form.is_some_and(|form| form.kind == FormKind::ClaudeSubscription)
            || self
                .view()
                .is_some_and(|view| view.kind == ProviderKind::AnthropicSubscription))
            && self.list.is_some_and(|list| !offers_claude(list))
    }

    pub(super) fn view(&self) -> Option<&'a ProviderView> {
        match self.form {
            FormState::Saved { view, .. } => Some(view),
            _ => None,
        }
    }

    /// The operation table. Keep all entry points on this policy, including actions that
    /// do not issue a command but can replace or rebind a draft.
    pub(super) fn decide(
        &self,
        op: Operation<'_>,
        form: Option<&ProviderForm>,
        activity: &Activity<'_>,
    ) -> Decision {
        use FormState::*;
        let state = self.form;
        let form_clean = match state {
            Written | Empty | Saved { draft: None, .. } => true,
            Unknown { has_form, .. } => !has_form,
            New { edited, .. }
            | Gone { edited }
            | Saved {
                draft: Some(Draft { edited, .. }),
                ..
            } => !edited,
            Orphan => false,
        };
        let clean = form_clean && !activity.limit_edited;
        if matches!(op, Operation::CloseWithoutConfirmation) {
            return if clean {
                Decision::Allow
            } else {
                Decision::Deny
            };
        }
        // A draft or an existing profile can outlive the Core that offered it.
        // Keep inspection, deletion, selection and discarding an edit available.
        if self.unsupported(form) {
            match op {
                Operation::InvalidateFetch => return Decision::Allow,
                Operation::Save
                | Operation::SaveAndSignIn
                | Operation::Fetch
                | Operation::FetchPanel
                | Operation::KeepAsNew
                | Operation::Duplicate
                | Operation::Edit
                | Operation::Reopen
                | Operation::Account => return Decision::Deny,
                _ => {}
            }
        }
        let fetchable = matches!(
            state,
            Saved {
                draft: None | Some(Draft { current: true, .. }),
                ..
            }
        );
        let draft_ready = matches!(state, New { .. })
            && form.is_some_and(|form| form.draft_fetch_missing().is_none());
        let matching_saved = activity
            .fetch_target
            .is_some_and(|target| self.view().is_some_and(|view| target.matches(view)));
        let matching_draft = matches!(state, New { .. })
            && activity
                .fetch_target
                .zip(form)
                .is_some_and(|(target, form)| target.matches_form(form));
        let matching_fetch = matching_saved || matching_draft;
        if matches!(op, Operation::FetchPanel) {
            return if (fetchable && matching_saved) || matching_draft {
                Decision::Allow
            } else {
                Decision::Deny
            };
        }
        if matches!(op, Operation::InvalidateFetch) {
            // A failed read is not evidence of a change. While waiting for the write, no
            // provider is attached, but a readable snapshot can still show that the fetched
            // connection disappeared. After the wait only the attached target can retain it.
            let changed = activity
                .fetch_target
                .zip(self.list)
                .is_some_and(|(target, list)| {
                    if matches!(state, Written) {
                        match target {
                            FetchTarget::Draft(_) => true,
                            FetchTarget::Saved { .. } => {
                                !list.providers.iter().any(|view| target.matches(view))
                            }
                        }
                    } else {
                        !matching_fetch
                    }
                });
            return if changed {
                Decision::Allow
            } else {
                Decision::Deny
            };
        }
        if matches!((op, state), (Operation::Reconcile, Gone { .. })) {
            return if activity.saving_provider {
                Decision::DeferGone
            } else {
                Decision::Allow
            };
        }
        if activity.busy || activity.saving_provider || matches!(state, Written) {
            return Decision::Deny;
        }
        if matches!(state, Unknown { .. }) {
            return if matches!(op, Operation::Discard) && form.is_some() {
                Decision::Allow
            } else {
                Decision::Deny
            };
        }
        let allowed = match op {
            Operation::Save | Operation::SaveAndSignIn => {
                let Some(form) = form.filter(|f| f.based_on.is_some()) else {
                    return Decision::Deny;
                };
                let sign_in = matches!(op, Operation::SaveAndSignIn);
                if form.kind.draft_sign_in().is_some()
                    && (sign_in || (matches!(state, New { .. }) && activity.draft_signing))
                {
                    return Decision::Deny;
                }
                if !matches!(
                    state,
                    New { current: true, .. }
                        | Saved {
                            draft: Some(Draft { edited: true, .. }),
                            ..
                        }
                ) || (sign_in && (form.kind.login().is_none() || !activity.can_start_login))
                {
                    return Decision::Deny;
                }
                if let Some(view) = self.view()
                    && form.name.trim() != view.name
                    && activity.signing_in
                {
                    return Decision::Invalid(
                        "Finish or cancel the sign-in before renaming this provider.".into(),
                    );
                }
                return match form.to_input() {
                    Ok(input)
                        if matches!(state, New { .. })
                            && self.list.is_some_and(|list| {
                                list.providers.iter().any(|p| p.name == input.name())
                            }) =>
                    {
                        Decision::Invalid(format!(
                            "A provider named \"{}\" already exists. Choose another name.",
                            input.name()
                        ))
                    }
                    Ok(input) => Decision::Save(Box::new(input)),
                    Err(reason) => Decision::Invalid(reason),
                };
            }
            Operation::Reopen => matches!(
                state,
                New { current: false, .. }
                    | Saved {
                        draft: Some(Draft { current: false, .. }),
                        ..
                    }
            ),
            Operation::Fetch => (fetchable || draft_ready) && !activity.fetching,
            Operation::KeepAsNew => matches!(state, Orphan),
            Operation::Add => clean,
            Operation::Duplicate => {
                clean
                    && self
                        .view()
                        .is_some_and(|view| ProviderForm::from_view(view).is_some())
            }
            Operation::Select(name) => {
                clean
                    && self
                        .list
                        .is_some_and(|list| list.providers.iter().any(|view| view.name == name))
            }
            Operation::Discard => {
                // The form's Discard drops the form only; a typed limit is dropped by its own
                // Discard button, so it does not enable this one.
                form.is_some() && (!form_clean || matches!(state, New { .. } | Gone { .. }))
            }
            Operation::Reconcile => {
                matches!(
                    state,
                    Empty
                        | Saved {
                            draft: Some(Draft {
                                current: false,
                                edited: false
                            }),
                            ..
                        }
                ) || matches!(state, Saved { view, draft: None } if ProviderForm::from_view(view).is_some())
            }
            Operation::Account => self.view().is_some(),
            Operation::Delete => self.view().is_some() && !activity.signing_in,
            Operation::Edit => form.is_some(),
            Operation::OpenConfigFile => matches!(state, Saved { .. }),
            Operation::RefreshCredentials => !activity.auth_busy,
            Operation::CloseWithoutConfirmation
            | Operation::FetchPanel
            | Operation::InvalidateFetch => {
                unreachable!("handled above")
            }
        };
        if allowed {
            Decision::Allow
        } else {
            Decision::Deny
        }
    }
}
