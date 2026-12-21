use std::path::{Path, PathBuf};

use egui::OutputCommand;
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};

use super::super::{clear_link_base, render_markdown, render_markdown_with_base, set_link_base};

fn expected_absolute(path: &Path) -> &Path {
    let text = path.to_str().unwrap();
    Path::new(text.strip_prefix(r"\\?\").unwrap_or(text))
}

fn project() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    (dir, root)
}

fn harness(source: &str, root: &Path) -> Harness<'static> {
    let (source, root) = (source.to_owned(), root.to_path_buf());
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui(move |ui| {
            render_markdown_with_base(ui, &source, "link-menu", Some(&root), Some(&root));
        });
    harness.run_steps(2);
    harness
}

fn choose(harness: &mut Harness<'_>, link: &str, item: &str) -> Vec<OutputCommand> {
    harness.get_by_label(link).click_secondary();
    harness.run();
    harness.get_by_label(item).click();
    harness.step();
    harness.output().platform_output.commands.clone()
}

fn copied(commands: &[OutputCommand]) -> Option<&str> {
    commands.iter().find_map(|command| match command {
        OutputCommand::CopyText(text) => Some(text.as_str()),
        _ => None,
    })
}

#[test]
fn file_link_menu_opens_and_copies_repo_relative_and_absolute_paths() {
    // Given: an agent message linking a project file with a line anchor.
    let (_dir, root) = project();
    let mut harness = harness("See [main](src/main.rs#L3).", &root);

    // When / Then: Open takes the same route as a left click.
    let commands = choose(&mut harness, "main", "Open");
    assert!(commands.iter().any(
        |command| matches!(command, OutputCommand::OpenUrl(url) if url.url == "src/main.rs#L3")
    ));

    // When / Then: copies drop the anchor and use the requested form.
    let commands = choose(&mut harness, "main", "Copy relative path");
    let expected = Path::new("src").join("main.rs");
    assert_eq!(copied(&commands), expected.to_str());
    let commands = choose(&mut harness, "main", "Copy absolute path");
    let absolute = expected_absolute(&root)
        .join("src")
        .join("main.rs")
        .display()
        .to_string();
    assert_eq!(copied(&commands), Some(absolute.as_str()));
}

#[test]
fn file_link_outside_the_project_only_copies_its_absolute_path() {
    // Given: a link to an absolute path outside the project root.
    let (_dir, root) = project();
    let (_other, outside) = project();
    let target = outside.join("src").join("main.rs");
    let uri = url::Url::from_file_path(&target).unwrap();
    let mut harness = harness(&format!("[elsewhere]({uri})"), &root);

    // When: its menu opens.
    harness.get_by_label("elsewhere").click_secondary();
    harness.run();
    // Then: no relative form exists, but the absolute path can be copied.
    assert!(
        harness
            .get_by_label("Copy relative path")
            .accesskit_node()
            .is_disabled()
    );
    harness.get_by_label("Copy absolute path").click();
    harness.step();
    assert_eq!(
        copied(&harness.output().platform_output.commands),
        expected_absolute(&target).to_str()
    );
}

#[test]
fn external_link_menu_opens_in_browser_and_copies_url() {
    // Given: a web link.
    let (_dir, root) = project();
    let mut harness = harness("[docs](https://example.com/guide)", &root);

    // When / Then: no path entries; the URL is opened or copied verbatim.
    let commands = choose(&mut harness, "docs", "Copy URL");
    assert_eq!(copied(&commands), Some("https://example.com/guide"));
    harness.get_by_label("docs").click_secondary();
    harness.run();
    assert!(harness.query_by_label("Copy relative path").is_none());
    harness.get_by_label("Open in browser").click();
    harness.step();
    assert!(harness.output().platform_output.commands.iter().any(
        |command| matches!(command, OutputCommand::OpenUrl(url) if url.url == "https://example.com/guide")
    ));
}

#[test]
fn a_link_with_another_scheme_is_text_and_never_handed_to_the_desktop() {
    // Given: links whose schemes are not http or https, one of them in a table cell,
    // and a web link beside them.
    let (_dir, root) = project();
    let mut harness = harness(
        "[web](https://example.com)\n\n[mail](mailto:me@example.com)\n\n\
         [remote](file://otherhost/etc/hosts)\n\n[custom](evil-scheme://run)\n\n\
         [anchor](#heading)\n\n\
         | Link |\n| --- |\n| [cell](vscode://open) |\n| [cell anchor](#heading) |\n",
        &root,
    );

    // Then: only the web link shows the pointing hand of a link; the others are plain
    // text.
    let pointing = |harness: &mut Harness<'_>, label: &str| {
        harness.get_by_label(label).hover();
        harness.run();
        harness.output().platform_output.cursor_icon == egui::CursorIcon::PointingHand
    };
    assert!(pointing(&mut harness, "web"));
    for label in ["mail", "remote", "custom", "anchor", "cell", "cell anchor"] {
        assert!(!pointing(&mut harness, label), "{label} is still a link");
        // When: it is clicked, or its menu is asked for.
        harness.get_by_label(label).click();
        harness.step();
        harness.get_by_label(label).click_secondary();
        harness.run();

        // Then: no menu offers to open it and no OpenUrl command is emitted.
        assert!(
            harness.query_by_label("Open in browser").is_none(),
            "{label}"
        );
        let commands = &harness.output().platform_output.commands;
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, OutputCommand::OpenUrl(_))),
            "{label}: {commands:?}"
        );
    }
}

#[test]
fn a_relative_link_menu_follows_the_base_the_shell_collects_links_with() {
    // Given: markdown with no base of its own, as an evaluation report is drawn, and a
    // shell that resolves local links against a project.
    let (_dir, root) = project();
    let source = "[main](src/main.rs#L3)";
    let mut harness = Harness::builder().allow_missing_glyphs().build_ui({
        let root = root.clone();
        move |ui| {
            set_link_base(ui.ctx(), Some(&root));
            render_markdown(ui, source, "ambient-base");
            clear_link_base(ui.ctx());
        }
    });
    harness.run_steps(2);

    // When / Then: Open takes the same route as a left click, and the path copies
    // are offered from that base.
    let commands = choose(&mut harness, "main", "Open");
    assert!(commands.iter().any(
        |command| matches!(command, OutputCommand::OpenUrl(url) if url.url == "src/main.rs#L3")
    ));
    let commands = choose(&mut harness, "main", "Copy absolute path");
    let absolute = expected_absolute(&root)
        .join("src")
        .join("main.rs")
        .display()
        .to_string();
    assert_eq!(copied(&commands), Some(absolute.as_str()));
}

#[test]
fn a_relative_link_menu_without_a_shell_base_says_it_cannot_open() {
    // Given: the shell has no base to resolve local links against.
    let mut harness = Harness::builder().allow_missing_glyphs().build_ui(|ui| {
        set_link_base(ui.ctx(), None);
        render_markdown(ui, "[main](src/main.rs)", "no-base");
        clear_link_base(ui.ctx());
    });
    harness.run_steps(2);

    // When / Then: its menu offers no browser, and Open is disabled.
    harness.get_by_label("main").click_secondary();
    harness.run();
    assert!(harness.query_by_label("Open in browser").is_none());
    assert!(harness.get_by_label("Open").accesskit_node().is_disabled());
}

#[test]
fn table_cell_links_share_the_link_menu() {
    // Given: a file link inside a rendered table cell.
    let (_dir, root) = project();
    let mut harness = harness("| File |\n| --- |\n| [cell](src/main.rs) |\n", &root);

    // When / Then: the same copy actions are available there.
    let commands = choose(&mut harness, "cell", "Copy relative path");
    let expected = Path::new("src").join("main.rs");
    assert_eq!(copied(&commands), expected.to_str());
}
