//! The size bounds around the warnings: they change neither what `view_fits` accepts nor whether
//! the view can be edited, and the largest reply still fits one frame.
use super::super::bindings::{MAX_VIEW_BYTES, view_fits};
use super::super::tests::NoModel;
use super::super::*;
use crate::projection::Projection;
use event_bus::EventBus;
use runtime::AgentRuntime;
use workbench_protocol::{
    envelope::{ReplyEnvelope, ReplyPayload, ReplyResult, ServerFrame},
    framing::encode_frame,
    handshake::WireLimits,
    ids::RequestId,
    limits::DEFAULT_FRAME_BYTES,
    namespaces::settings::{
        BindingSettingsView, ImageInputCheck, ImageInputStatus, ImageInputWarning,
        MAX_IMAGE_INPUT_WARNINGS_PER_TARGET, MAX_ROUTE_CANDIDATES, MAX_ROUTE_USERS, MAX_ROUTES,
        RouteCandidateView, RouteView, SettingsProblem, SettingsReply,
    },
    queries::QueryReply,
};

/// The most the warnings add to a reply: both lists full, every value at its longest.
const MAX_WARNINGS_PART_BYTES: usize = 61_531;

fn view_of_file(text: &str) -> BindingSettingsView {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), text).unwrap();
    let bus = Arc::new(EventBus::new(64));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        Arc::new(NoModel),
    );
    let handle = tokio::runtime::Handle::current();
    let projection = Projection::new(runtime, &handle, Default::default());
    let area = SettingsArea::with_parts(SettingsParts {
        config_dir: dir.path().to_path_buf(),
        startup: Arc::new(config::Config::default()),
        reload_models: Arc::new(|| Ok(())),
        tasks: super::super::super::AreaTasks::new(handle),
        source: projection.source("settings").unwrap(),
        features: Arc::new(feature_options::Unwired),
        model_fetch: provider_models::ModelFetch::unsupported(),
    });
    area.binding_settings(None).unwrap()
}

/// A file of `routes` routes, each listing 24 long effort levels, with `padding` more bytes
/// spread over the route names: each of them is one byte of the view.
fn padded_file(routes: usize, mut padding: usize) -> String {
    let efforts: Vec<String> = (0..24)
        .map(|level| format!("\"{level:02}{}\"", "e".repeat(200)))
        .collect();
    let mut text = format!(
        "version = 3\n\
         [providers.local]\n\
         type = \"openai-compatible\"\n\
         base_url = \"http://localhost:1/v1\"\n\
         api_key_env = \"KEY\"\n\
         models = [{{ id = \"m\", enabled = true, effort_levels = [{}] }}, \"n\"]\n\
         default_model = \"m\"\n\
         [routing.routes]\n\
         multimodal_looker = [{{ profile = \"local\" }}, {{ profile = \"local\", model = \"n\" }}]\n\
         worker = [{{ profile = \"local\" }}]\n",
        efforts.join(", ")
    );
    for route in 0..routes {
        let extra = padding.min(200);
        padding -= extra;
        text.push_str(&format!(
            "r{route:03}{} = [{{ profile = \"local\" }}]\n",
            "x".repeat(extra)
        ));
    }
    assert_eq!(padding, 0, "the route names cannot take the padding");
    text
}

fn editable_bytes(view: &BindingSettingsView) -> usize {
    let mut view = view.clone();
    view.image_input = None;
    serde_json::to_vec(&view).unwrap().len()
}

// Given: files whose editable view is exactly the size bound, and one byte over it
// When: each view is read and judged as a save judges it
// Then: the first is editable and carries every warning; the second has no content and no warning
#[tokio::test]
async fn warnings_do_not_move_the_size_bound_of_the_view() {
    let one = editable_bytes(&view_of_file(&padded_file(1, 0)));
    let per_route = editable_bytes(&view_of_file(&padded_file(2, 0))) - one;
    let routes = 1 + (MAX_VIEW_BYTES - one) / per_route;
    let padding = (MAX_VIEW_BYTES - one) % per_route;

    let exact = padded_file(routes, padding);
    let view = view_of_file(&exact);
    assert_eq!(view.problem, None);
    assert_eq!(editable_bytes(&view), MAX_VIEW_BYTES);
    let check = view.image_input.as_ref().unwrap();
    assert_eq!(
        (check.multimodal_looker.len(), check.visual.len()),
        (2, 1),
        "every warning is sent although the view leaves no room"
    );
    view.validate().unwrap();
    assert!(view_fits(&exact, "default", MAX_VIEW_BYTES));

    let over = padded_file(routes, padding + 1);
    let view = view_of_file(&over);
    assert_eq!(view.problem, Some(SettingsProblem::DocumentTooLarge));
    assert_eq!(view.image_input, None);
    assert!(!view_fits(&over, "default", MAX_VIEW_BYTES));
}

// Given: one file whose looker and `visual` models are set to accept images or not
// When: the settings view is read and a model is composed from the same file
// Then: the warnings say the setting is false exactly for the targets a new run is not offered
#[tokio::test]
async fn the_warnings_agree_with_what_a_new_run_is_offered() {
    for sees in [false, true] {
        let text = format!(
            "version = 3\n\
             [providers.local]\n\
             type = \"openai-compatible\"\n\
             base_url = \"http://localhost:1/v1\"\n\
             api_key_env = \"KEY\"\n\
             models = [{{ id = \"m\", enabled = true, image_input = {sees} }}]\n\
             default_model = \"m\"\n\
             [routing.routes]\n\
             multimodal_looker = [{{ profile = \"local\" }}]\n\
             worker = [{{ profile = \"local\" }}]\n"
        );
        let view = view_of_file(&text);
        let warned = |warnings: &[ImageInputWarning]| {
            warnings
                .iter()
                .any(|warning| warning.status == ImageInputStatus::SettingFalse)
        };
        let (looker, visual) = view.image_input.as_ref().map_or((false, false), |check| {
            (warned(&check.multimodal_looker), warned(&check.visual))
        });

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), &text).unwrap();
        let config = config::Config::load(&config::LoadOptions {
            user_config_dir: Some(dir.path().to_path_buf()),
            read_env: false,
            ..Default::default()
        })
        .unwrap();
        let model = runtime::compose::compose_routed_model(
            &config,
            routing::ComposeDeps {
                credential_store: Arc::new(
                    sandbox::credential::FileCredentialStore::open(dir.path().join("credentials"))
                        .unwrap(),
                ),
                event_bus: None,
                env: Arc::new(routing::MapEnv::from_iter([("KEY", "offline-test-key")])),
                catalog: model::ModelCatalog::new(),
                factory: routing::factory::FactoryOptions::default(),
            },
            Some(dir.path().join("catalog")),
        )
        .unwrap();
        let hidden = runtime::AgentModel::hidden_image_targets(model.as_ref(), None).unwrap();

        assert_eq!((looker, visual), (!sees, !sees));
        assert_eq!(
            (hidden.multimodal_looker, hidden.worker_visual),
            (looker, visual)
        );
    }
}

/// The largest editable view: every route with every candidate, padded to the size bound.
fn largest_view() -> BindingSettingsView {
    let candidate = RouteCandidateView {
        provider_profile: "local".into(),
        model: None,
        auto: false,
        kind: None,
        speed: Default::default(),
        daybreak: Default::default(),
    };
    let mut view = BindingSettingsView::unavailable(
        SettingsRevision::from_bytes(&[1; 32]),
        "default".into(),
        SettingsProblem::InvalidConfig,
    );
    view.problem = None;
    view.routes = (0..MAX_ROUTES)
        .map(|route| RouteView {
            name: format!("r{route:03}"),
            candidates: vec![candidate.clone(); MAX_ROUTE_CANDIDATES],
            efforts: Vec::new(),
            explicit_users: Vec::new(),
            implicit_users: Vec::new(),
            fits_conversation: true,
            fits_image_generation: false,
        })
        .collect();
    let mut missing = MAX_VIEW_BYTES - editable_bytes(&view);
    // A further user of a route costs its quotes and comma besides its text.
    'routes: for route in &mut view.routes {
        for _ in 0..MAX_ROUTE_USERS {
            if missing < 300 {
                break 'routes;
            }
            let before = route.explicit_users.len();
            route.explicit_users.push("u".repeat(200));
            missing -= if before == 0 { 202 } else { 203 };
        }
    }
    for route in &mut view.routes {
        let extra = missing.min(200);
        route.name.push_str(&"x".repeat(extra));
        missing -= extra;
    }
    view
}

// Given: the largest editable view and both warning lists full, with the longest values
// When: the reply is encoded as the core sends it
// Then: it fits one frame of the default size
#[test]
fn the_largest_view_with_every_warning_fits_one_frame() {
    let mut view = largest_view();
    assert_eq!(editable_bytes(&view), MAX_VIEW_BYTES);
    // Distinct references of the longest decimal widths the bounds allow.
    let warnings: Vec<ImageInputWarning> = (0..MAX_IMAGE_INPUT_WARNINGS_PER_TARGET)
        .map(|index| ImageInputWarning {
            route: u16::try_from(MAX_ROUTES - 32 + index / 16).unwrap(),
            candidate: u16::try_from(MAX_ROUTE_CANDIDATES - 16 + index % 16).unwrap(),
            status: ImageInputStatus::ModelsDevNoImage,
        })
        .collect();
    view.image_input = Some(ImageInputCheck {
        catalog_fetched_at: Some(u64::MAX),
        multimodal_looker: warnings.clone(),
        visual: warnings,
    });
    assert_eq!(
        serde_json::to_vec(&view).unwrap().len() - MAX_VIEW_BYTES,
        MAX_WARNINGS_PART_BYTES
    );
    let frame = ServerFrame::Reply(ReplyEnvelope {
        request_id: RequestId::new("r".repeat(64)).unwrap(),
        result: ReplyResult::Success(ReplyPayload::Query(QueryReply::Settings(
            SettingsReply::BindingSettings(Box::new(view)),
        ))),
    });
    frame.validate(&WireLimits::default()).unwrap();
    encode_frame(&frame, DEFAULT_FRAME_BYTES).expect("the largest bindings reply fits one frame");
}
