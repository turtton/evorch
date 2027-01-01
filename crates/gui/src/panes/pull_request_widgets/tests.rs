use super::*;
use egui_kittest::{Harness, kittest::NodeT, kittest::Queryable};

fn input(limit: u32, used: u32, limit_reached: bool) -> AutoFixInput<'static> {
    AutoFixInput {
        thread: "t1",
        link_revision: 4,
        open: true,
        failing: true,
        checks_pending: false,
        enabled: !limit_reached,
        destination: Some("t1"),
        policy_link_revision: Some(4),
        policy_revision: 9,
        used,
        reserved: 0,
        limit,
        limit_reached,
        global_enabled: true,
        cooldown_until_ns: None,
        stop_reason: None,
        head_notice: None,
        this_stopped: false,
        suppressed: false,
        head_from_agent: true,
        head_sha: Some("abc"),
    }
}

fn chip_texts(controls: &AutoFixControls) -> Vec<&str> {
    controls
        .chips
        .iter()
        .map(|chip| chip.text.as_str())
        .collect()
}

#[test]
fn the_count_is_told_against_the_limit_the_owner_gives() {
    let controls = auto_fix_controls_of(&input(5, 2, false), 0);
    assert!(controls.on_here);
    assert_eq!(chip_texts(&controls), ["3 left"]);
    assert_eq!(
        controls.chips[0].hover.as_deref(),
        Some("2 of 5 automatic sends used")
    );
    assert!(controls.reset.is_none());
    assert!(controls.send.enabled);
}

#[test]
fn the_limit_stop_is_what_the_owner_says_not_a_count_reached() {
    let stopped = auto_fix_controls_of(&input(5, 2, true), 0);
    assert_eq!(chip_texts(&stopped), ["Limit reached 2/5"]);
    assert!(!stopped.toggle.enabled);
    assert!(stopped.reset.as_ref().is_some_and(|reset| reset.enabled));
    let mut running = input(5, 5, false);
    running.enabled = true;
    let running = auto_fix_controls_of(&running, 0);
    assert!(running.reset.is_none());
    assert_eq!(chip_texts(&running), ["0 left"]);
}

#[test]
fn a_failure_expands_the_bar_once_and_a_repoll_of_it_never_again() {
    let mut memory = BarMemory::default();
    assert!(
        !memory.observe(Some(1), Some(PrGlyph::Failing)),
        "the first view is a baseline"
    );
    assert!(!memory.observe(Some(1), Some(PrGlyph::Pending)));
    assert!(memory.observe(Some(1), Some(PrGlyph::Failing)));
    assert!(!memory.observe(Some(1), Some(PrGlyph::Failing)));
    assert!(!memory.observe(Some(1), Some(PrGlyph::Unknown)));
    assert!(
        !memory.observe(Some(1), Some(PrGlyph::Failing)),
        "recovering into the same failure is no move"
    );
    assert!(
        !memory.observe(Some(2), Some(PrGlyph::Failing)),
        "a new link starts a new baseline"
    );
}

#[test]
fn a_check_label_nobody_knows_is_shown_as_it_is() {
    assert_eq!(conclusion_word(Some("timed_out")), "timed out");
    assert_eq!(conclusion_word(Some("other")), "unfinished");
    assert_eq!(conclusion_word(None), "unfinished");
    assert_eq!(conclusion_word(Some("brand_new")), "brand_new");
    let unknown = CheckRow {
        name: "x",
        status: "waiting",
        conclusion: None,
    };
    assert_eq!(verdict_of_labels(&[unknown], true), Verdict::Pending);
}

// Given: check lists mixing the finished and unfinished, every conclusion the facts carry, and
// complete and partial lists
// When: the verdict is taken over their labels
// Then: a finished failure fails the list whether or not it is complete or others still run;
// otherwise an unfinished check keeps it pending; otherwise an empty or partial list is unknown
// (a partial list never passes); otherwise it passes only if every check passed
#[test]
fn the_verdict_over_labels_combines_completion_conclusion_and_the_lists_completeness() {
    fn row<'a>(status: &'a str, conclusion: Option<&'a str>) -> CheckRow<'a> {
        CheckRow {
            name: "check",
            status,
            conclusion,
        }
    }
    let done = |conclusion| row("completed", Some(conclusion));
    let cases: Vec<(Vec<CheckRow<'_>>, bool, Verdict)> = vec![
        (vec![], true, Verdict::Unknown),
        (vec![], false, Verdict::Unknown),
        (vec![done("success")], true, Verdict::Passing),
        (vec![done("success")], false, Verdict::Unknown),
        (
            vec![done("success"), done("neutral"), done("skipped")],
            true,
            Verdict::Passing,
        ),
        (vec![done("failure")], true, Verdict::Failing),
        (vec![done("failure")], false, Verdict::Failing),
        (vec![done("timed_out")], true, Verdict::Failing),
        (vec![done("startup_failure")], true, Verdict::Failing),
        (
            vec![row("in_progress", None), done("failure")],
            false,
            Verdict::Failing,
        ),
        (vec![row("in_progress", None)], true, Verdict::Pending),
        (vec![row("queued", None)], false, Verdict::Pending),
        (
            vec![done("success"), row("in_progress", None)],
            true,
            Verdict::Pending,
        ),
        (
            vec![row("in_progress", Some("failure"))],
            true,
            Verdict::Pending,
        ),
        (vec![done("cancelled")], true, Verdict::Unsettled),
        (vec![row("completed", None)], true, Verdict::Unsettled),
        (
            vec![done("success"), done("action_required")],
            true,
            Verdict::Unsettled,
        ),
        (vec![done("cancelled")], false, Verdict::Unknown),
    ];
    for (checks, complete, expected) in cases {
        assert_eq!(
            verdict_of_labels(&checks, complete),
            expected,
            "{checks:?} complete={complete}"
        );
    }
}

fn link_button_disabled(input: &str, ready: bool) -> bool {
    let reading = Reading::unchecked(input);
    let mut text = input.to_owned();
    let harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui(move |ui| {
            link_dialog_view(ui.ctx(), &mut text, &reading, ready, None);
        });
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Link")
        .accesskit_node()
        .is_disabled()
}

#[test]
fn text_the_core_reads_enables_link_only_when_the_thread_is_ready() {
    assert_eq!(Reading::unchecked("  "), Reading::Empty);
    assert_eq!(Reading::unchecked("o/r#7"), Reading::Unchecked);
    assert!(!link_button_disabled("o/r#7", true));
    assert!(link_button_disabled("o/r#7", false));
    assert!(link_button_disabled("", true));
}

// Given: an open pull request without a failure, a closed one, and an opted-out failing one
// When: the controls are computed
// Then: a closed pull request offers neither switch nor send, one without a failed check
// offers the switch and says there is nothing to send, and an opted-out failing one offers both
#[test]
fn the_switch_and_the_send_follow_the_state_of_the_pull_request() {
    let mut closed = input(5, 0, false);
    closed.open = false;
    closed.failing = false;
    let controls = auto_fix_controls_of(&closed, 0);
    assert!(!controls.toggle.enabled);
    assert_eq!(controls.toggle.hover, "The pull request is not open");
    assert!(!controls.send.enabled);

    let mut passing = input(5, 0, false);
    passing.failing = false;
    passing.enabled = false;
    passing.destination = None;
    let controls = auto_fix_controls_of(&passing, 0);
    assert!(controls.toggle.enabled);
    assert!(!controls.send.enabled);
    assert_eq!(controls.send.hover, "No failed check to send");

    let mut opted_out = input(5, 0, false);
    opted_out.enabled = false;
    opted_out.destination = None;
    let controls = auto_fix_controls_of(&opted_out, 0);
    assert!(!controls.on_here);
    assert!(controls.toggle.enabled && controls.send.enabled);
    assert!(controls.chips.is_empty());
}

// Given: auto fix on in another thread
// Then: this thread says so, turning it on here is offered as a move that names the thread it
// moves from, and the owner's sends are not counted as this thread's
#[test]
fn auto_fix_on_in_another_thread_is_said_and_turning_it_on_here_names_the_move() {
    let mut elsewhere = input(5, 2, false);
    elsewhere.destination = Some("t2");
    let controls = auto_fix_controls_of(&elsewhere, 0);
    assert!(!controls.on_here);
    assert_eq!(chip_texts(&controls), ["On in another thread"]);
    assert_eq!(controls.moves_from.as_deref(), Some("t2"));
    assert!(controls.toggle.enabled);
    assert!(controls.toggle.hover.contains("instead of"));
}

// Given: sends used and sends reserved for notices not taken yet
// Then: both count against what is left, and the hover gives the sum against the limit
#[test]
fn reserved_sends_count_against_what_is_left() {
    let mut reserving = input(3, 1, false);
    reserving.reserved = 1;
    let controls = auto_fix_controls_of(&reserving, 0);
    assert_eq!(chip_texts(&controls), ["1 left"]);
    assert_eq!(
        controls.chips[0].hover.as_deref(),
        Some("2 of 3 automatic sends used")
    );
    reserving.reserved = 2;
    assert_eq!(
        auto_fix_controls_of(&reserving, 0).chips[0].tone,
        ChipTone::Warning
    );
}

// Given: a failing head that is not confirmed as the agent's push, a failure whose checks are
// still running, and the global switch off
// Then: each is its own chip, none of them stops the person's send, and a head the agent
// pushed with finished checks has none
#[test]
fn what_makes_auto_fix_wait_is_said_and_never_stops_the_person() {
    let mut external = input(5, 0, false);
    external.head_from_agent = false;
    let controls = auto_fix_controls_of(&external, 0);
    assert!(chip_texts(&controls).contains(&"External commit"));
    assert!(controls.send.enabled);

    let mut running = input(5, 0, false);
    running.checks_pending = true;
    let controls = auto_fix_controls_of(&running, 0);
    assert!(chip_texts(&controls).contains(&"Waiting for checks"));
    assert!(!chip_texts(&controls).contains(&"External commit"));
    assert!(controls.send.enabled);

    let mut off = input(5, 0, false);
    off.global_enabled = false;
    let controls = auto_fix_controls_of(&off, 0);
    assert!(chip_texts(&controls).contains(&"Off by settings"));
    assert!(controls.send.enabled);

    let ready = auto_fix_controls_of(&input(5, 0, false), 0);
    assert_eq!(chip_texts(&ready), ["5 left"]);
}

mod description {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    use super::*;

    /// Takes every image request (and answers none), whatever the address.
    #[derive(Clone, Default)]
    struct RecordingLoader(Arc<Mutex<Vec<String>>>);

    impl egui::load::ImageLoader for RecordingLoader {
        fn id(&self) -> &str {
            concat!(module_path!(), "::RecordingLoader")
        }

        fn load(
            &self,
            _: &egui::Context,
            uri: &str,
            _: egui::load::SizeHint,
        ) -> egui::load::ImageLoadResult {
            self.0.lock().unwrap().push(uri.to_owned());
            Err(egui::load::LoadError::NotSupported)
        }

        fn forget(&self, _: &str) {}

        fn forget_all(&self) {}

        fn byte_size(&self) -> usize {
            0
        }
    }

    struct Drawn {
        harness: Harness<'static>,
        requested: Arc<Mutex<Vec<String>>>,
        opened: Rc<RefCell<Vec<String>>>,
    }

    impl Drawn {
        fn requested(&self) -> Vec<String> {
            self.requested.lock().unwrap().clone()
        }

        fn has_label_containing(&self, text: &str) -> bool {
            self.harness
                .query_all_by_label_contains(text)
                .next()
                .is_some()
        }
    }

    /// Draws `markdown` as a pull request's description (`passive`) or, for the control of the
    /// tests, as an ordinary viewer would.
    fn draw(markdown: String, passive: bool) -> Drawn {
        let loader = RecordingLoader::default();
        let requested = loader.0.clone();
        let opened = Rc::new(RefCell::new(Vec::new()));
        let sink = opened.clone();
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(400.0, 900.0))
            .build_ui(move |ui| {
                crate::theme::install(ui.ctx());
                let width = ui.available_width();
                if passive {
                    super::super::body::show(ui, &markdown, width);
                } else {
                    egui_commonmark::CommonMarkViewer::new().show(
                        ui,
                        &mut egui_commonmark::CommonMarkCache::default(),
                        &markdown,
                    );
                }
                ui.ctx().output(|output| {
                    sink.borrow_mut()
                        .extend(output.commands.iter().filter_map(|command| match command {
                            egui::OutputCommand::OpenUrl(open) => Some(open.url.clone()),
                            _ => None,
                        }));
                });
            });
        harness.ctx.add_image_loader(Arc::new(loader));
        harness.run_steps(4);
        Drawn {
            harness,
            requested,
            opened,
        }
    }

    /// Every kind of address an image can name, among them the ones that reach the disk (the
    /// preview scheme the local loader of this window serves, `file:` and a relative path).
    const DESTINATIONS: [&str; 6] = [
        "http://tracker.example.com/pixel.png",
        "https://tracker.example.com/pixel.png",
        "img/local.png",
        "file:///etc/passwd",
        "data:image/png;base64,iVBORw0KGgo=",
        "evorch-preview://preview/secret.png",
    ];

    /// The same image, and raw HTML, in every place the viewer reads events from.
    fn hostile(destination: &str) -> String {
        let image = format!("![ALT-TEXT]({destination})");
        format!(
            "SURROUND-START\n\n\
             top {image}\n\n\
             | head | cell |\n|---|---|\n| cell {image} | <b>HTML-CELL</b> <img src=\"{destination}\"> |\n\n\
             > quoted {image}\n> <div>HTML-QUOTE</div>\n\n\
             > [!NOTE]\n> alerted {image}\n> <div>HTML-ALERT</div>\n\n\
             - item {image} <span>HTML-ITEM</span>\n  - nested {image}\n\n\
             linked [![ALT-TEXT]({destination})](https://example.com/page)\n\n\
             by reference ![ALT-TEXT][img]\n\n[img]: {destination}\n\n\
             <div>HTML-BLOCK</div>\n\n\
             inline <b>HTML-INLINE</b> <img src=\"{destination}\"> tail\n\n\
             <img src=\"{destination}\">\n\n\
             SURROUND-END"
        )
    }

    // Given: a description with an image, in every kind of address, and raw HTML, in the text, a
    // table cell, a quote, an alert, a list item, a link and a reference / When: it is drawn as
    // a pull request's description / Then: no image is requested from any loader, no HTML tag or
    // block is drawn (as a widget or as text; the plain text between inline tags stays), and the
    // text around them is
    #[test]
    fn images_and_raw_html_are_never_loaded_or_drawn_wherever_they_sit() {
        for destination in DESTINATIONS {
            let drawn = draw(hostile(destination), true);
            assert_eq!(drawn.requested(), Vec::<String>::new(), "{destination}");
            for wanted in [
                "SURROUND-START",
                "top",
                "quoted",
                "alerted",
                "item",
                "nested",
                "inline",
                "HTML-CELL",
                "HTML-ITEM",
                "HTML-INLINE",
                "tail",
                "SURROUND-END",
            ] {
                assert!(
                    drawn.has_label_containing(wanted),
                    "{wanted} is not drawn for {destination}"
                );
            }
            for hidden in [
                "ALT-TEXT",
                "HTML-QUOTE",
                "HTML-ALERT",
                "HTML-BLOCK",
                "<",
                "src=",
            ] {
                assert!(
                    !drawn.has_label_containing(hidden),
                    "{hidden} is drawn for {destination}"
                );
            }
        }
    }

    // Given: the same descriptions / When: they are drawn by an ordinary viewer instead / Then:
    // its images are requested, which is what the test above guards against (the recorder sees
    // what a viewer asks for)
    #[test]
    fn an_ordinary_viewer_would_request_those_images() {
        for destination in DESTINATIONS {
            let drawn = draw(hostile(destination), false);
            assert!(
                !drawn.requested().is_empty(),
                "the recorder missed the request for {destination}"
            );
        }
    }

    const LINKS: &str = "[web](https://example.com/a) [plain](http://example.com/b) \
        [file](file:///etc/hosts) [mail](mailto:me@example.com) [script](javascript:alert) \
        [preview](evorch-preview://preview/x) [relative](src/main.rs) [fragment](#top) \
        <https://auto.example.com/c>";

    // Given: a description with links of every kind / When: it is drawn and the pointer rests
    // on each / Then: nothing is opened; only a click opens, and only an absolute http(s)
    // address, once, at the address written; any other link is plain text a click does nothing to
    #[test]
    fn a_link_is_opened_only_by_a_click_and_only_when_it_is_a_web_address() {
        let mut drawn = draw(LINKS.to_owned(), true);
        assert!(drawn.opened.borrow().is_empty(), "drawing opens nothing");
        for name in [
            "web", "plain", "file", "mail", "script", "preview", "relative", "fragment",
        ] {
            drawn.harness.get_by_label(name).hover();
            drawn.harness.run_steps(2);
        }
        assert!(drawn.opened.borrow().is_empty(), "hovering opens nothing");

        for name in ["file", "mail", "script", "preview", "relative", "fragment"] {
            drawn.harness.get_by_label(name).click();
            drawn.harness.run_steps(2);
            assert!(drawn.opened.borrow().is_empty(), "{name} was opened");
        }
        for (name, url) in [
            ("web", "https://example.com/a"),
            ("plain", "http://example.com/b"),
        ] {
            drawn.opened.borrow_mut().clear();
            drawn.harness.get_by_label(name).click();
            drawn.harness.run_steps(2);
            assert_eq!(*drawn.opened.borrow(), [url], "{name}");
        }
    }

    // Given: a description that is Markdown from section to section, with names of no kind a
    // template would have / When: it is drawn / Then: every section is there as written
    // (headings and lists as such, the code as code), nothing summarized or picked
    #[test]
    fn the_description_is_drawn_whole_as_markdown() {
        let drawn = draw(
            "# First\n\nintro words\n\n## Zebra notes\n\n- alpha\n- beta\n\n### Quux\n\n`inline code`\n\n```\nfenced code\n```\n\n## The very last section\n\nfinal words"
                .to_owned(),
            true,
        );
        for text in [
            "First",
            "intro words",
            "Zebra notes",
            "alpha",
            "beta",
            "Quux",
            "inline code",
            "The very last section",
            "final words",
        ] {
            assert!(drawn.has_label_containing(text), "{text}");
        }
        assert!(!drawn.has_label_containing("# "), "markers are not text");
    }
}

// Given: a pull request with a failed check, in every preset
// When: its "Checks" tab is drawn, open or not
// Then: the tab's name reads at 4.5:1 on what is painted under it
#[test]
fn the_checks_tab_of_a_failed_pull_request_is_readable_in_every_preset() {
    use crate::theme::style::{ThemePreset, install_preset, tests::drawn_contrast};
    for preset in ThemePreset::ALL {
        for open in [PrTab::Overview, PrTab::Checks] {
            let mut harness = Harness::builder()
                .allow_missing_glyphs()
                .build_ui(move |ui| {
                    install_preset(ui.ctx(), preset);
                    let facts = FactsRows {
                        state: PullRequestState::Open,
                        base_branch: "main",
                        head_branch: "topic",
                        head_sha: "abc",
                        review: ReviewDecision::None,
                        checks: vec![CheckRow {
                            name: "test",
                            status: "completed",
                            conclusion: Some("failure"),
                        }],
                        checks_complete: true,
                    };
                    let view = BarView {
                        number: Some(7),
                        label: None,
                        title: None,
                        body: None,
                        diff_totals: None,
                        tab: open,
                        links: Vec::new(),
                        switch: false,
                        selected: None,
                        glyph: PrGlyph::Failing,
                        ci: String::new(),
                        statuses: Vec::new(),
                        fetched_at_ns: None,
                        failure_message: None,
                        facts: None,
                        local_head: None,
                        mismatches: Vec::new(),
                        auto_fix: None,
                        expanded: true,
                        now_ns: 0,
                        actions_enabled: true,
                    };
                    tab_button(ui, &view, &facts, PrTab::Checks, &mut None);
                });
            harness.run_steps(3);
            let ratio = drawn_contrast(&harness, "Checks", preset.palette().CANVAS);
            assert!(ratio >= 4.5, "{preset:?}, {open:?} open: {ratio}");
        }
    }
}

// Given: a suggested pull request on every ground, in every preset
// When: its "Link PR" button is at rest, hovered and focused
// Then: the button's text reads at 4.5:1 on what is painted under it
#[test]
fn link_pr_is_readable_on_every_ground_in_every_preset() {
    use crate::theme::style::{
        ThemePreset, install_preset,
        tests::{drawn_contrast, grounds},
    };
    for preset in ThemePreset::ALL {
        for (ground, fill) in grounds(&preset.palette()) {
            let mut harness = Harness::builder()
                .allow_missing_glyphs()
                .build_ui(move |ui| {
                    install_preset(ui.ctx(), preset);
                    candidate_offer(ui, "o/r#7", true);
                });
            for state in ["at rest", "hovered", "focused"] {
                let button = harness.get_by_label("Link PR o/r#7");
                match state {
                    "hovered" => button.hover(),
                    "focused" => button.focus(),
                    _ => {}
                }
                harness.run_steps(3);
                let ratio = drawn_contrast(&harness, LINK_LABEL, fill);
                assert!(ratio >= 4.5, "{preset:?} {state} on {ground}: {ratio}");
            }
        }
    }
}
