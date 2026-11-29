//! Provider form classification, and the shared policy for UI, commands and reconciliation.
use super::*;
use workbench_protocol::namespaces::settings::ProviderInput;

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
    ProviderForm::new(
        kind,
        new_provider_defaults(kind.new_provider(), &list.provider_templates, |name| {
            list.providers.iter().any(|p| p.name == name)
        }),
    )
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Operation<'a> {
    Save,
    SaveAndSignIn,
    Reopen,
    Fetch,
    FetchPanel,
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

#[derive(Default)]
pub(super) struct Activity {
    pub busy: bool,
    pub saving_provider: bool,
    pub fetching: bool,
    pub can_start_login: bool,
    pub signing_in: bool,
    pub auth_busy: bool,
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

impl<'a> ProviderState<'a> {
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
        activity: &Activity,
    ) -> Decision {
        use FormState::*;
        let state = self.form;
        let clean = match state {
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
        if matches!(op, Operation::CloseWithoutConfirmation) {
            return if clean {
                Decision::Allow
            } else {
                Decision::Deny
            };
        }
        if matches!(op, Operation::FetchPanel) {
            return if matches!(
                state,
                Saved {
                    draft: None | Some(Draft { current: true, .. }),
                    ..
                }
            ) {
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
            Operation::Fetch => {
                !activity.fetching && self.decide(Operation::FetchPanel, form, activity).allowed()
            }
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
                form.is_some() && (!clean || matches!(state, New { .. } | Gone { .. }))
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
            Operation::OpenConfigFile => {
                matches!(state, Saved { view, draft: None } if ProviderForm::from_view(view).is_none())
            }
            Operation::RefreshCredentials => !activity.auth_busy,
            Operation::CloseWithoutConfirmation | Operation::FetchPanel => {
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
