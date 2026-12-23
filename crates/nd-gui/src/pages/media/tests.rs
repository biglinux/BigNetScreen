use super::*;
use crate::pages::preview;
use gtk::{gdk, gdk_pixbuf::Pixbuf, glib};

/// A PNG of 800 by 400 pixels of one translucent color.
fn translucent_photo() -> PathBuf {
    let path =
        std::env::temp_dir().join(format!("bignetscreen-thumbnail-{}.png", std::process::id()));
    let pixbuf =
        Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, true, 8, 800, 400).expect("fixture pixels");
    pixbuf.fill(0x12345680);
    pixbuf.savev(&path, "png", &[]).expect("fixture PNG");
    path
}

#[test]
#[ignore = "requires a graphical GTK session and image loader"]
fn lazy_library_thumbnails_keep_pixels() {
    let page = launched();
    let context = glib::MainContext::default();
    flush();
    assert_eq!(page.model().scan_generation, 0);
    assert!(page.model().listed.is_empty());

    let path = translucent_photo();
    context.block_on(async {
        let permits = preview::SLOTS
            .acquire_many(2)
            .await
            .expect("thumbnail slots");
        let job = relm4::spawn(preview::load(path.clone(), MediaKind::Photo));
        glib::timeout_future(std::time::Duration::from_millis(50)).await;
        assert!(!job.is_finished(), "decoder concurrency must be bounded");
        drop(permits);
        let thumbnail = job
            .await
            .expect("worker completed")
            .expect("thumbnail decoded")
            .image
            .expect("photo preview");
        assert_eq!((thumbnail.width, thumbnail.height), (360, 180));
        assert!(thumbnail.alpha);
        assert_eq!(&thumbnail.pixels.as_ref()[..4], &[0x12, 0x34, 0x56, 0x80]);
        let texture = thumbnail.texture(360);
        let queue_texture = thumbnail.texture(48);
        assert!(queue_texture.width() <= 48 && queue_texture.height() <= 48);
        assert_eq!((texture.width(), texture.height()), (360, 180));

        std::fs::write(&path, b"invalid image").expect("invalid fixture");
        assert!(
            relm4::spawn(preview::load(path.clone(), MediaKind::Photo))
                .await
                .expect("worker completed")
                .is_err()
        );
    });
    std::fs::remove_file(path).expect("remove fixture");

    let window = gtk::Window::new();
    window.set_child(Some(page.widget()));
    window.present();
    flush();
    assert_eq!(page.model().scan_generation, 1);
    window.set_visible(false);
    window.present();
    flush();
    assert_eq!(
        page.model().scan_generation,
        1,
        "showing the page again must not reload it"
    );
    window.close();
}

/// The page in the program's own style, not on screen yet.
fn launched() -> Controller<MediaPage> {
    adw::init().expect("GTK session");
    big_gtk_kit::css::install(
        include_str!("../../style.css"),
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    MediaPage::builder().launch(()).detach()
}

/// Lets the page take in what it was sent.
fn flush() {
    let moment = glib::timeout_future(std::time::Duration::from_millis(60));
    glib::MainContext::default().block_on(moment);
}

fn video(name: &str) -> MediaFile {
    MediaFile {
        path: PathBuf::from(name),
        kind: MediaKind::Video,
        content_type: "video/mp4",
        native: true,
        size: 1024,
        tracks: nd_core::media::TrackChoice::default(),
        text_subtitle: false,
        remux: None,
    }
}

#[test]
#[ignore = "requires a graphical GTK session"]
fn queue_edits_sync_tiles() {
    let page = launched();
    let first = video("/tmp/Video & friends.mp4");
    let second = video("/tmp/Another video.mp4");
    let files = vec![first.clone(), second.clone()];
    page.emit(MediaMsg::Inspected(0, files.clone(), vec![]));
    flush();
    assert_eq!(page.model().chosen.len(), 2);
    assert!(
        page.model().tiles.get(0).unwrap().selected,
        "picked files must appear selected"
    );
    let row = page
        .widgets()
        .queue_list
        .row_at_index(0)
        .and_downcast::<adw::ActionRow>()
        .expect("queue row");
    assert_eq!(
        row.subtitle().as_deref(),
        Some("/tmp/Video & friends.mp4"),
        "a plain-text row shows the path as written"
    );
    page.emit(MediaMsg::Scanned(0, vec![second]));
    flush();
    assert_eq!(
        page.model().chosen.len(),
        2,
        "changing the library must retain the queue"
    );
    assert!(page.model().tiles.get(0).unwrap().selected);
    page.emit(MediaMsg::Remove(first.path));
    flush();
    assert_eq!(
        page.model().chosen.len(),
        1,
        "off-grid files must be removable"
    );
    page.emit(MediaMsg::Clear);
    flush();
    assert!(page.model().chosen.is_empty());
    assert!(!page.model().tiles.get(0).unwrap().selected);
    page.emit(MediaMsg::Inspected(0, files, vec![]));
    flush();
    assert!(
        page.model().chosen.is_empty(),
        "late inspection cannot undo clear"
    );
}

fn button(widget: &gtk::Widget, tooltip: &str) -> Option<gtk::Button> {
    if let Ok(button) = widget.clone().downcast::<gtk::Button>()
        && button.tooltip_text().as_deref() == Some(tooltip)
    {
        return Some(button);
    }
    let mut child = widget.first_child();
    while let Some(widget) = child {
        if let Some(found) = button(&widget, tooltip) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

/// 42 seconds into the first of `files`, three minutes long.
fn paused_in_first(files: &[MediaFile]) -> MediaStatus {
    MediaStatus {
        position: 1,
        total: files.len(),
        title: files[0].title(),
        queue: files.iter().map(|file| file.path.clone()).collect(),
        playback: nd_core::media::PlaybackState {
            paused: true,
            seconds: 42.0,
            duration: Some(180.0),
            can_pause: true,
            can_seek: true,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Writes the page as drawn to the file `BIGNETSCREEN_MEDIA_TEST_SNAPSHOT`
/// names, when it names one.
fn save_snapshot(page: &Controller<MediaPage>, window: &gtk::Window) {
    if let Ok(path) = std::env::var("BIGNETSCREEN_MEDIA_TEST_SNAPSHOT") {
        page.widget().allocate(900, 750, -1, None);
        let snapshot = gtk::Snapshot::new();
        window.snapshot_child(page.widget(), &snapshot);
        let node = snapshot.to_node().expect("rendered media page");
        let renderer = gtk::gsk::CairoRenderer::new();
        renderer
            .realize(None::<&gdk::Surface>)
            .expect("a rendered page");
        renderer
            .render_texture(&node, None)
            .save_to_png(path)
            .expect("a rendered page");
        renderer.unrealize();
    }
}

#[test]
#[ignore = "requires a graphical GTK session"]
fn playback_enables_its_controls() {
    let page = launched();
    let files = vec![
        video("/tmp/Video & friends.mp4"),
        video("/tmp/Another video.mp4"),
    ];
    page.emit(MediaMsg::Inspected(0, files.clone(), vec![]));
    page.emit(MediaMsg::Status(Some(paused_in_first(&files))));
    flush();
    assert!(page.model().playing());
    assert!(page.model().queue_line().contains("0:42 / 3:00"));
    for tooltip in [
        tr!("Resume"),
        tr!("Back 10 seconds"),
        tr!("Forward 10 seconds"),
        tr!("Next file"),
    ] {
        assert!(
            button(page.widget().upcast_ref(), &tooltip)
                .expect("playback control")
                .is_sensitive()
        );
    }

    let window = gtk::Window::builder()
        .default_width(900)
        .default_height(750)
        .child(page.widget())
        .build();
    window.present();
    flush();
    save_snapshot(&page, &window);
    page.emit(MediaMsg::Interrupted);
    flush();
    assert!(!page.model().playing());
    assert_eq!(page.model().chosen.len(), 2, "to be sent again");
    page.emit(MediaMsg::Status(Some(paused_in_first(&files))));
    page.emit(MediaMsg::Status(None));
    flush();
    assert!(
        page.model().chosen.is_empty(),
        "finished playback clears selection"
    );
    page.emit(MediaMsg::Requeue(files));
    flush();
    assert_eq!(
        page.model().chosen.len(),
        2,
        "a switched queue stays listed"
    );
    window.close();
}
