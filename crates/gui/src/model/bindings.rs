//! One role profile as the core read it from the settings file: the source of the Routing and
//! Agent roles drafts, and what a draft is rebased onto when the file changes under it.
//!
//! The view is the core's: it is read, never parsed or composed here, and the screens save with
//! commands that quote its revision (every unsaved route in one command, one role at a time).

use std::collections::BTreeMap;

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
    /// the one the draft started from: it is then marked conflicted, and is only discarded. A
    /// route whose name field holds a name not yet accepted (`typing`) has an edit too.
    ///
    /// `saved` are the routes this client just wrote, each as (name it had, name it has now):
    /// the file holds them, so they are no longer edits.
    /// `typing` is an unaccepted rename (route key, typed destination), which must be checked
    /// against the new file just like an accepted rename.
    pub fn adopt_routing(
        &self,
        model: &mut RoutingSettingsModel,
        saved: &[(&str, &str)],
        typing: Option<(&str, &str)>,
    ) {
        let fresh = RoutingSettingsModel::seed_from_view(&self.view).routes;
        for (old, new) in saved {
            model.route_name_edits.remove(*old);
            model.routes.remove(*old);
            model.base_routes.remove(*old);
            model.new_routes.remove(*old);
            if let Some(candidates) = fresh.get(*new) {
                model.routes.insert((*new).into(), candidates.clone());
                model.base_routes.insert((*new).into(), candidates.clone());
            }
            if model.selected.as_deref() == Some(*old) {
                model.selected = Some((*new).into());
            }
            if model.pending_new_route.as_deref() == Some(*old) {
                model.pending_new_route = None;
            }
        }
        let mut drafted = model.dirty_routes();
        if let Some((key, _)) = typing
            && model.routes.contains_key(key)
            && !drafted.iter().any(|name| name == key)
        {
            drafted.push(key.to_owned());
        }
        // An ordinary conflict stays until the draft is discarded or comes to equal the file.
        // An unconfirmed save retains its draft independently of the new base.
        let held = std::mem::take(&mut model.conflicted);
        let mut conflicted = model.unconfirmed.clone();
        for (name, candidates) in &fresh {
            if drafted.contains(name) {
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
            // A route not saved yet whose temporary key or name the file now has (another client
            // wrote it, or this client's own save was overwritten): it cannot be saved as a new
            // route. It is marked new for good (a draft without the mark gets it here), so no
            // later view makes it look like an edit of the route that has the key.
            if model.route_is_new(name) && fresh.contains_key(name) {
                model.new_routes.insert(name.clone());
                conflicted.insert(name.clone());
            }
            let destination = typing
                .filter(|(key, _)| *key == name)
                .map_or_else(|| model.shown_name(name), |(_, typed)| typed.trim());
            if destination != name.as_str()
                && fresh.contains_key(destination)
                && (held.contains(name) || !model.base_routes.contains_key(destination))
            {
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
            copy_role(&mut model.agents, &fresh, address);
            copy_role(&mut model.base_agents, &fresh, address);
        }
        let dirty = model.dirty_roles();
        // As for routes, equality with the new base cannot settle an unconfirmed save.
        let held = std::mem::take(&mut model.conflicted);
        let mut conflicted = model.unconfirmed.clone();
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
