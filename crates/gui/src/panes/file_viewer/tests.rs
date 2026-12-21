use super::*;

#[test]
fn resolves_editor_and_file_uri_links_without_consuming_external_urls() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hello world.rs");
    std::fs::write(&path, "fn main() {}\n").unwrap();
    let canonical = path.canonicalize().unwrap();
    for link in ["hello%20world.rs:12:3", "./hello%20world.rs#L12-L20"] {
        assert_eq!(
            resolve_file_link(link, Some(dir.path())),
            Some(FileLink {
                path: canonical.clone(),
                line: Some(12)
            })
        );
    }
    let uri = url::Url::from_file_path(&path).unwrap();
    assert_eq!(
        resolve_file_link(&format!("{uri}#L8"), None),
        Some(FileLink {
            path: canonical,
            line: Some(8)
        })
    );
    assert_eq!(
        resolve_file_link(&format!("{}:5", path.display()), None)
            .unwrap()
            .line,
        Some(5)
    );
    for url in [
        "https://example.com:8080/a.rs#L4",
        "mailto:me@example.com",
        "#heading",
        "//example.com/foo",
        "data:text/plain,x",
    ] {
        assert!(resolve_file_link(url, Some(dir.path())).is_none(), "{url}");
    }
    assert!(resolve_file_link("relative.rs", None).is_none());
}

#[test]
fn only_this_panes_local_open_commands_are_consumed() {
    let ctx = egui::Context::default();
    ctx.open_url(egui::OpenUrl::new_tab("outside.rs"));
    ctx.open_url(egui::OpenUrl::new_tab("source.rs:4"));
    ctx.open_url(egui::OpenUrl::new_tab("https://example.com"));
    ctx.copy_text("copy".into());
    let temp = tempfile::tempdir().unwrap();
    let links = take_file_links(&ctx, 1, Some(temp.path()));
    assert_eq!(
        links,
        [FileLink {
            path: temp.path().join("source.rs"),
            line: Some(4)
        }]
    );
    ctx.output(|output| {
        assert_eq!(output.commands.len(), 3);
        assert!(matches!(&output.commands[0], egui::OutputCommand::OpenUrl(url) if url.url == "outside.rs"));
        assert!(matches!(&output.commands[1], egui::OutputCommand::OpenUrl(url) if url.url == "https://example.com"));
        assert!(matches!(&output.commands[2], egui::OutputCommand::CopyText(text) if text == "copy"));
    });
}

#[test]
fn loads_text_png_and_jpeg_and_rejects_oversized_or_binary_files() {
    let dir = tempfile::tempdir().unwrap();
    let text = dir.path().join("main.rs");
    std::fs::write(&text, "fn main() {}\n").unwrap();
    assert!(matches!(load_file(&text), Ok(LoadedFile::Text(source)) if source.contains("fn main")));
    for extension in ["png", "jpg"] {
        let path = dir.path().join(format!("image.{extension}"));
        image::RgbImage::new(4, 3).save(&path).unwrap();
        assert!(
            matches!(load_file(&path), Ok(LoadedFile::Image(image)) if image.resolution() == [4, 3])
        );
    }
    let large_image = dir.path().join("too-wide.png");
    image::RgbImage::new(MAX_IMAGE_SIDE + 1, 1)
        .save(&large_image)
        .unwrap();
    assert!(load_file(&large_image).is_err());
    let too_big = dir.path().join("too-big");
    std::fs::File::create(&too_big)
        .unwrap()
        .set_len(MAX_FILE_BYTES + 1)
        .unwrap();
    assert!(load_file(&too_big).is_err());
    let binary = dir.path().join("binary");
    std::fs::write(&binary, b"a\0b").unwrap();
    assert!(load_file(&binary).is_err());
    assert!(load_file(dir.path()).is_err());
    assert!(load_file(&dir.path().join("missing")).is_err());
}

#[test]
fn source_preview_highlights_keywords_and_markdown_renders_local_images() {
    use egui::load::ImageLoader as _;
    use egui_kittest::{Harness, kittest::Queryable};
    let dir = tempfile::tempdir().unwrap();
    let markdown = dir.path().join("readme.md");
    std::fs::write(
        &markdown,
        "# Preview heading\n\n![Local preview](picture.png)\n\n| Image |\n| --- |\n| ![Table preview](picture.png) |\n",
    )
    .unwrap();
    image::RgbImage::new(4, 3)
        .save(dir.path().join("picture.png"))
        .unwrap();
    let loader = Arc::new(LocalImageLoader::default());
    let (installed, viewed) = (loader.clone(), markdown.clone());
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui(move |ui| {
            // Installed before the pane runs, so the markdown renderer finds this
            // loader registered and the test can wait on the loads it starts.
            if !ui.ctx().is_loader_installed(installed.id()) {
                ui.ctx().add_image_loader(installed.clone());
            }
            file_viewer_pane(ui, &viewed, None);
        });
    wait_for_file_for_tests(&harness.ctx, &markdown);
    harness.step();
    let images: Vec<_> = loader
        .cache
        .lock()
        .unwrap()
        .values()
        .map(|file| file.slot.clone())
        .collect();
    assert!(!images.is_empty(), "the markdown requested its images");
    for slot in &images {
        wait_for_slot(slot);
    }
    harness.run();
    assert!(harness.query_by_label("Preview heading").is_some());
    assert!(
        image_shapes(&harness) >= 2,
        "standalone and table images must render"
    );

    let ctx = egui::Context::default();
    let style = egui::Style::default();
    let job = highlight(
        &ctx,
        &style,
        &CodeTheme::from_style(&style),
        "fn main() { let text = \"hi\"; }",
        "rs",
    );
    let colors: std::collections::HashSet<_> = job
        .sections
        .iter()
        .map(|section| section.format.color)
        .collect();
    assert!(colors.len() > 1, "source must have syntax colors");
}

fn image_shapes(harness: &egui_kittest::Harness<'_, ()>) -> usize {
    harness.output().shapes.iter().filter(|shape| {
        matches!(&shape.shape, egui::epaint::Shape::Rect(rect) if rect.brush.as_ref().is_some_and(|brush| matches!(brush.fill_texture_id, egui::TextureId::Managed(id) if id > 0)))
    }).count()
}

/// Blocks on the loader's completion signal instead of polling frames.
fn wait_loaded(cache: &FileCache) {
    wait_for_slot(&cache.slot);
}

fn pending_reload(harness: &egui_kittest::Harness<'_, ()>, path: &Path) -> Option<FileCache> {
    harness
        .ctx
        .data_mut(|data| data.get_temp::<ReloadWatch>(watch_id(path)))
        .and_then(|watch| watch.next)
}

#[test]
fn preview_reloads_on_disk_changes_without_flashing_to_loading() {
    use egui_kittest::{Harness, kittest::Queryable};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    std::fs::write(&path, "first version\n").unwrap();
    let viewed = path.clone();
    // A zero poll interval checks the file on every frame.
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui(move |ui| file_viewer(ui, &viewed, None, Duration::ZERO));

    // Given: the preview shows the file's current content.
    harness.step();
    let initial = harness
        .ctx
        .data_mut(|data| data.get_temp::<FileCache>(cache_id(&path)))
        .expect("load started");
    wait_loaded(&initial);
    harness.step();
    assert!(harness.query_by_label("first version").is_some());
    assert!(pending_reload(&harness, &path).is_none(), "unchanged file");

    // When: the file changes on disk.
    std::fs::write(&path, "second, longer version\n").unwrap();
    harness.step();

    // Then: the old content stays visible while the new version loads ...
    let next = pending_reload(&harness, &path).expect("reload started");
    assert!(harness.query_by_label("first version").is_some());
    assert!(harness.query_by_label("Loading file…").is_none());
    wait_loaded(&next);
    // ... and replaces it once ready (one frame swaps, the next renders).
    harness.step();
    harness.step();
    assert!(harness.query_by_label("second, longer version").is_some());
    assert!(harness.query_by_label("first version").is_none());

    // When: the file disappears, the preview reports it instead of stale text.
    std::fs::remove_file(&path).unwrap();
    harness.step();
    wait_loaded(&pending_reload(&harness, &path).expect("reload after removal"));
    harness.step();
    harness.step();
    assert!(
        harness
            .query_by_label_contains("Cannot open file")
            .is_some()
    );

    // When: it reappears, the new content is shown again.
    std::fs::write(&path, "restored\n").unwrap();
    harness.step();
    wait_loaded(&pending_reload(&harness, &path).expect("reload after restore"));
    harness.step();
    harness.step();
    assert!(harness.query_by_label("restored").is_some());
}

#[test]
fn header_copies_repo_relative_path_and_offers_absolute_path_on_right_click() {
    use egui_kittest::{Harness, kittest::Queryable};
    // Given: a project file open in the viewer.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    let path = root.join("src/lib.rs");
    std::fs::write(&path, "pub fn lib() {}\n").unwrap();
    let absolute = path.display().to_string();
    let absolute = absolute
        .strip_prefix(r"\\?\")
        .unwrap_or(&absolute)
        .to_owned();
    let (viewed, project) = (path.clone(), root.clone());
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui(move |ui| file_viewer_pane(ui, &viewed, Some(&project)));
    // `run` below cannot settle while the pane still shows its loading state.
    wait_for_file_for_tests(&harness.ctx, &path);
    harness.run_steps(2);
    let copied = |harness: &Harness<'_>| {
        harness
            .output()
            .platform_output
            .commands
            .iter()
            .find_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            })
    };

    // When / Then: the header button copies the repo-relative path.
    harness.get_by_label("Copy relative path").click();
    harness.step();
    assert_eq!(
        copied(&harness),
        Some(Path::new("src").join("lib.rs").display().to_string())
    );

    // When / Then: the path label's menu also copies the absolute path.
    harness.get_by_label(&absolute).click_secondary();
    harness.run();
    harness.get_by_label("Copy absolute path").click();
    harness.step();
    assert_eq!(copied(&harness), Some(absolute));
}

#[cfg(unix)]
#[test]
fn escaped_colons_in_relative_unix_names_are_not_uri_schemes() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("report:final.md");
    std::fs::write(&file, "report").unwrap();
    for (link, line) in [
        ("report%3Afinal.md", None),
        ("report%3Afinal.md:7", Some(7)),
    ] {
        assert_eq!(
            resolve_file_link(link, Some(temp.path())),
            Some(FileLink {
                path: file.canonicalize().unwrap(),
                line
            })
        );
    }
    assert!(!is_file_link("mailto:editor@example.com"));
}

#[test]
fn nonlocal_file_urls_never_reach_the_desktop_or_start_an_image_load() {
    let ctx = egui::Context::default();
    let count = install_image_loader_for_tests(&ctx);
    for url in [
        "file://otherhost/path.png",
        "file://otherhost/C:/path.png",
        "file:////otherhost/C:/path.png",
    ] {
        assert!(!is_file_link(url));
        ctx.open_url(egui::OpenUrl::new_tab(url));
        let result = ctx.try_load_image(
            &format!("evorch-preview://{url}"),
            egui::load::SizeHint::default(),
        );
        assert!(result.is_err());
    }
    assert_eq!(count(), 0);
    assert!(take_file_links(&ctx, 0, None).is_empty());
    assert!(ctx.output(|output| output.commands.is_empty()));
}

#[cfg(windows)]
#[test]
fn native_file_links_share_one_local_drive_path_and_location() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("資料 1.rs");
    std::fs::write(&file, b"file").unwrap();
    let canonical = file.canonicalize().unwrap();
    let uri = file_url_of_path(&canonical).unwrap();
    let expected = Some(FileLink {
        path: canonical.clone(),
        line: Some(17),
    });
    for link in [
        format!("{uri}#L17"),
        format!("{uri}:17:2"),
        format!(
            "{}#line=17",
            uri.as_str().replacen("file:///", "file://localhost/", 1)
        ),
        format!("{}:17:2", canonical.display()),
        format!("{}:17", file.display()),
        format!("{}#L17-L18", file.to_str().unwrap().replace('\\', "/")),
    ] {
        assert_eq!(resolve_file_link(&link, None), expected, "{link}");
    }
    assert_eq!(
        resolve_file_link("資料%201.rs:17", Some(&root.path().canonicalize().unwrap())),
        expected
    );
    let preview = image_uri(&canonical).unwrap();
    let path = path_of_file_url(preview.strip_prefix(IMAGE_SCHEME).unwrap()).unwrap();
    assert_eq!(path.canonicalize().unwrap(), canonical);
}

#[cfg(windows)]
#[test]
fn only_local_drive_or_relative_file_links_are_clickable() {
    for link in [
        "C:12",
        "C:12:3",
        "C:foo.rs",
        "C%3A12",
        "/etc/hosts",
        r"\rooted",
        r"\\server\share\file",
        r"\\?\UNC\server\share\file",
        r"\\.\C:\file",
        r"\\?\C:\folder\..\file",
        r"%5C%5Cserver%5Cshare",
        r"C:\notes:other",
        "notes%3Aother",
        "notes:other:17",
        "file:///C:",
        "file:///C:/doc%3Astream",
        "file:///C:/NUL.txt",
        "COM1",
        "dir/prn",
        "test:1:2:3",
        "file://otherhost/C:/test",
        "file:////server/share/test",
    ] {
        assert!(!is_file_link(link), "{link}");
    }
    for link in [
        r"C:\資料\file.rs",
        "C:/資料/file.rs",
        "../lib.rs:14",
        "./C:12",
    ] {
        assert!(is_file_link(link), "{link}");
    }
}
