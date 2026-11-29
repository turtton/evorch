//! One role profile as the core read it from the settings file: the source of the Routing and
//! Agent roles drafts, and what a draft is rebased onto when the file changes under it.
//!
//! The view is the core's: it is read, never parsed or composed here, and the screens save one
//! item at a time with commands that quote its revision.

use std::collections::{BTreeMap, BTreeSet};

use workbench_protocol::namespaces::settings::{BindingSettingsView, SettingsRevision};

use super::role_profiles::RoleProfilePicker;
use super::role_settings::{ROLES, RoleSettingsModel, copy_role, role_eq};
use super::routing_settings::RoutingSettingsModel;

#[derive(Clone)]
pub struct Bindings {
    view: BindingSettingsView,
}

impl Bindings {
    pub fn new(view: BindingSettingsView) -> Self {
        Self { view }
    }

    /// The profile the view shows, which the commands that follow edits made from it name.
    pub fn profile(&self) -> &str {
        &self.view.profile
    }

    pub fn revision(&self) -> &SettingsRevision {
        &self.view.revision
    }

    fn picker(&self) -> RoleProfilePicker {
        RoleProfilePicker::new(self.view.profiles.clone(), Some(&self.view.profile), None)
    }

    /// Whether the file has a route named `name`.
    pub fn has_route(&self, name: &str) -> bool {
        self.view.routes.iter().any(|route| route.name == name)
    }

    /// Whether the file holds, as route `name`, the candidates the draft of route `key` has.
    pub fn holds_route(&self, model: &RoutingSettingsModel, key: &str, name: &str) -> bool {
        let fresh = RoutingSettingsModel::seed_from_view(&self.view).routes;
        model.routes.contains_key(key) && model.routes.get(key) == fresh.get(name)
    }

    /// Whether the file holds the binding, categories included, that the draft has for the role
    /// at `address`: the values compare as the numbers and lists they are.
    pub fn holds_role(&self, model: &RoleSettingsModel, address: &str) -> bool {
        let fresh = RoleSettingsModel::seed_from_view(&self.view).agents;
        role_eq(&model.agents, &fresh, address)
    }

    pub fn seed_routing(&self) -> RoutingSettingsModel {
        let mut model = RoutingSettingsModel::seed_from_view(&self.view);
        model.profiles = self.picker();
        model
    }

    pub fn seed_roles(&self) -> RoleSettingsModel {
        let mut model = RoleSettingsModel::seed_from_view(&self.view);
        model.profiles = self.picker();
        model
    }

    /// Takes what the file holds into a routing draft, keeping the edits of the routes that
    /// have some. A route with edits is kept as drafted unless the file's version of it is not
    /// the one the draft started from: it is then marked conflicted, and is only discarded.
    ///
    /// `saved` is a route this client just wrote, as (name it had, name it has now): it is what
    /// the file holds, so it is no longer an edit.
    pub fn adopt_routing(&self, model: &mut RoutingSettingsModel, saved: Option<(&str, &str)>) {
        let fresh = RoutingSettingsModel::seed_from_view(&self.view).routes;
        if let Some((old, new)) = saved {
            model.route_name_edits.remove(old);
            model.routes.remove(old);
            model.base_routes.remove(old);
            if let Some(candidates) = fresh.get(new) {
                model.routes.insert(new.into(), candidates.clone());
                model.base_routes.insert(new.into(), candidates.clone());
            }
            if model.selected.as_deref() == Some(old) {
                model.selected = Some(new.into());
            }
            if model.pending_new_route.as_deref() == Some(old) {
                model.pending_new_route = None;
            }
        }
        let drafted = model.dirty_routes();
        // A conflict stays until the draft is discarded (or comes to equal the file): saving
        // another route does not settle it, and the base below is overwritten by the file.
        let held = std::mem::take(&mut model.conflicted);
        let mut conflicted = BTreeSet::new();
        for (name, candidates) in &fresh {
            if drafted.contains(name) {
                // A draft the file already holds (a save whose result was not seen) is no conflict.
                if model.routes.get(name) != Some(candidates)
                    && (held.contains(name) || model.base_routes.get(name) != Some(candidates))
                {
                    conflicted.insert(name.clone());
                }
            } else {
                model.routes.insert(name.clone(), candidates.clone());
            }
        }
        for name in &drafted {
            // A route not saved yet whose name the file now has (another client wrote it, or
            // this client's own save was overwritten): it cannot be saved as a new route.
            if !model.base_routes.contains_key(name) && fresh.contains_key(model.shown_name(name)) {
                conflicted.insert(name.clone());
            }
            if !fresh.contains_key(name)
                && (model.base_routes.contains_key(name) || held.contains(name))
            {
                conflicted.insert(name.clone());
            }
        }
        model
            .routes
            .retain(|name, _| fresh.contains_key(name) || drafted.contains(name));
        model.base_routes = fresh;
        model.conflicted = conflicted;
        model.conflict = None;
        if model
            .selected
            .as_ref()
            .is_some_and(|name| !model.routes.contains_key(name))
        {
            model.selected = None;
        }
        model.refresh_references(&self.view);
        model.profiles.names.clone_from(&self.view.profiles);
    }

    /// The Agent roles counterpart of [`Self::adopt_routing`]. `renames` are the route renames a
    /// routing save just wrote into the file's bindings; the draft carries them too, its edits
    /// otherwise untouched. `saved` is the role this client just wrote.
    pub fn adopt_roles(
        &self,
        model: &mut RoleSettingsModel,
        renames: &BTreeMap<String, String>,
        saved: Option<&str>,
    ) {
        let fresh = RoleSettingsModel::seed_from_view(&self.view).agents;
        model.agents.rename_routes(renames);
        model.base_agents.rename_routes(renames);
        if let Some(address) = saved {
            copy_role(&mut model.base_agents, &fresh, address);
        }
        let dirty = model.dirty_roles();
        // As for routes: a conflict is kept until the role is discarded or matches the file.
        let held = std::mem::take(&mut model.conflicted);
        let mut conflicted = BTreeSet::new();
        for role in ROLES.iter() {
            if dirty.contains(&role) {
                if !role_eq(&model.agents, &fresh, role.address)
                    && (held.contains(role.address)
                        || !role_eq(&model.base_agents, &fresh, role.address))
                {
                    conflicted.insert(role.address);
                }
            } else {
                copy_role(&mut model.agents, &fresh, role.address);
            }
        }
        model.base_agents = fresh;
        model.conflicted = conflicted;
        model.refresh_references(&self.view);
        model.profiles.names.clone_from(&self.view.profiles);
    }
}
