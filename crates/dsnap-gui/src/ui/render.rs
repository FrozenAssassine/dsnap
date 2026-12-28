//! Test-only: draws the window's scenes to PNG files, so they can be looked
//! at without a desktop. egui hands over triangles and textures; this file
//! paints them in software, in the same sRGB space egui blends in.
//!
//! `DSNAP_RENDER_DIR` names the folder for the pictures; without it they go
//! to the temp folder.

use super::job_view::{ActiveJob, Kind};
use super::theme;
use super::{App, Dialog, Page};
use crate::backend::{Backend, Opening};
use crate::demo::DemoBackend;
use crate::i18n::Lang;
use crate::job::{Check, Outcome, Phase, Report, Step};
use crate::model::restore::Target;
use dsnap_core::restore::RestoreScope;
use eframe::egui::{self, epaint::Primitive, Color32, Pos2, Rect, TextureId, Vec2};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The smallest window.
const W: usize = 900;
/// Pictures are this much finer than the window, to judge edges by.
const FINE: usize = 2;
const WINDOW_H: usize = 600;
/// Height for the scenes that show a long page in full.
const TALL_H: usize = 1900;

/// Premultiplied RGBA, each channel 0..1, as egui's textures are.
type Px = [f32; 4];

struct Tex {
    w: usize,
    h: usize,
    px: Vec<Px>,
}

fn to_px(c: Color32) -> Px {
    let a = c.to_array();
    [
        a[0] as f32 / 255.0,
        a[1] as f32 / 255.0,
        a[2] as f32 / 255.0,
        a[3] as f32 / 255.0,
    ]
}

fn apply_textures(texs: &mut HashMap<TextureId, Tex>, delta: &egui::TexturesDelta) {
    for id in &delta.free {
        texs.remove(id);
    }
    for (id, d) in &delta.set {
        let [w, h] = d.image.size();
        let px: Vec<Px> = match &d.image {
            egui::epaint::ImageData::Color(c) => c.pixels.iter().map(|&c| to_px(c)).collect(),
            egui::epaint::ImageData::Font(f) => f.srgba_pixels(None).map(to_px).collect(),
        };
        match d.pos {
            None => {
                texs.insert(*id, Tex { w, h, px });
            }
            Some([x0, y0]) => {
                if let Some(t) = texs.get_mut(id) {
                    for y in 0..h {
                        for x in 0..w {
                            t.px[(y0 + y) * t.w + x0 + x] = px[y * w + x];
                        }
                    }
                }
            }
        }
    }
}

/// Signed doubled area of the triangle `a b c`.
fn edge(a: Pos2, b: Pos2, c: Pos2) -> f32 {
    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
}

fn sample(t: &Tex, uv: Pos2) -> Px {
    let x = (uv.x * t.w as f32 - 0.5).clamp(0.0, (t.w - 1) as f32);
    let y = (uv.y * t.h as f32 - 0.5).clamp(0.0, (t.h - 1) as f32);
    let (x0, y0) = (x.floor() as usize, y.floor() as usize);
    let (x1, y1) = ((x0 + 1).min(t.w - 1), (y0 + 1).min(t.h - 1));
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let at = |xx: usize, yy: usize| t.px[yy * t.w + xx];
    let mut out = [0.0f32; 4];
    for (k, o) in out.iter_mut().enumerate() {
        let top = at(x0, y0)[k] * (1.0 - fx) + at(x1, y0)[k] * fx;
        let bottom = at(x0, y1)[k] * (1.0 - fx) + at(x1, y1)[k] * fx;
        *o = top * (1.0 - fy) + bottom * fy;
    }
    out
}

/// Paints the meshes over `buf`, with source-over blending.
fn paint(
    buf: &mut [Px],
    prims: &[egui::ClippedPrimitive],
    texs: &HashMap<TextureId, Tex>,
    w: usize,
    h: usize,
) {
    let fine = FINE as f32;
    for cp in prims {
        let Primitive::Mesh(mesh) = &cp.primitive else {
            continue;
        };
        let clip = cp.clip_rect * fine;
        let tex = texs.get(&mesh.texture_id);
        for tri in mesh.indices.chunks_exact(3) {
            let v = [
                mesh.vertices[tri[0] as usize],
                mesh.vertices[tri[1] as usize],
                mesh.vertices[tri[2] as usize],
            ]
            .map(|mut v| {
                v.pos = (v.pos.to_vec2() * fine).to_pos2();
                v
            });
            let (p0, p1, p2) = (v[0].pos, v[1].pos, v[2].pos);
            let area = edge(p1, p2, p0);
            if area.abs() < 1e-6 {
                continue;
            }
            let min_x = p0.x.min(p1.x).min(p2.x).max(clip.min.x).max(0.0).floor() as usize;
            let min_y = p0.y.min(p1.y).min(p2.y).max(clip.min.y).max(0.0).floor() as usize;
            let max_x =
                (p0.x.max(p1.x).max(p2.x).min(clip.max.x).min(w as f32) as usize).min(w - 1);
            let max_y =
                (p0.y.max(p1.y).max(p2.y).min(clip.max.y).min(h as f32) as usize).min(h - 1);
            let cols = [to_px(v[0].color), to_px(v[1].color), to_px(v[2].color)];
            for y in min_y..=max_y {
                for x in min_x..=max_x {
                    let c = Pos2::new(x as f32 + 0.5, y as f32 + 0.5);
                    if !clip.contains(c) {
                        continue;
                    }
                    let w0 = edge(p1, p2, c) / area;
                    let w1 = edge(p2, p0, c) / area;
                    let w2 = 1.0 - w0 - w1;
                    // A pixel on the seam of two triangles belongs to one of
                    // them: which one is told by the direction of the edge.
                    let out = |w: f32, a: Pos2, b: Pos2| {
                        let d = (b - a) * area.signum();
                        w < 0.0 || (w == 0.0 && (d.y < 0.0 || (d.y == 0.0 && d.x < 0.0)))
                    };
                    if out(w0, p1, p2) || out(w1, p2, p0) || out(w2, p0, p1) {
                        continue;
                    }
                    let mut src = [0.0f32; 4];
                    for (k, s) in src.iter_mut().enumerate() {
                        *s = cols[0][k] * w0 + cols[1][k] * w1 + cols[2][k] * w2;
                    }
                    if let Some(t) = tex {
                        let uv = Pos2::new(
                            v[0].uv.x * w0 + v[1].uv.x * w1 + v[2].uv.x * w2,
                            v[0].uv.y * w0 + v[1].uv.y * w1 + v[2].uv.y * w2,
                        );
                        let s = sample(t, uv);
                        for k in 0..4 {
                            src[k] *= s[k];
                        }
                    }
                    let dst = &mut buf[y * w + x];
                    for k in 0..4 {
                        dst[k] = src[k] + dst[k] * (1.0 - src[3]);
                    }
                }
            }
        }
    }
}

/// Runs the window for a few frames and paints the last one.
fn frame(app: &mut App, dark: bool, w: usize, h: usize, end: bool) -> Vec<u8> {
    let ctx = egui::Context::default();
    theme::install_fonts(&ctx);
    let mut texs = HashMap::new();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(w as f32, h as f32));
    let mut last = None;
    for i in 0..4 {
        let mut input = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        if end {
            input.events = vec![
                egui::Event::PointerMoved(screen.center()),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, -100_000.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ];
        }
        if let Some(v) = input.viewports.get_mut(&input.viewport_id) {
            v.native_pixels_per_point = Some(FINE as f32);
        }
        let full = ctx.run(input, |c| app.ui(c, dark));
        apply_textures(&mut texs, &full.textures_delta);
        let prims = ctx.tessellate(full.shapes, full.pixels_per_point);
        if i == 3 {
            last = Some(prims);
        }
        // The image details are read on another thread: give it a moment.
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    let bg = to_px(theme::Palette::of(dark).panel);
    let (w, h) = (w * FINE, h * FINE);
    let mut buf = vec![bg; w * h];
    paint(&mut buf, &last.unwrap_or_default(), &texs, w, h);
    buf.iter()
        .flat_map(|p| (0..3).map(move |k| (p[k].clamp(0.0, 1.0) * 255.0).round() as u8))
        .collect()
}

fn write_png(path: &Path, rgb: &[u8], w: usize, h: usize) {
    let file = BufWriter::new(File::create(path).expect("create picture"));
    let mut enc = png::Encoder::new(file, (w * FINE) as u32, (h * FINE) as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().expect("png header");
    writer.write_image_data(rgb).expect("png data");
}

struct Scene {
    name: &'static str,
    dark: bool,
    setup: Box<dyn Fn(&mut App)>,
    w: usize,
    /// Picture height: the window, or a tall page shown in full.
    h: usize,
    elevated: bool,
    /// Scrolled to the end of the page.
    end: bool,
    lang: Lang,
}

fn tall(name: &'static str, dark: bool, setup: impl Fn(&mut App) + 'static) -> Scene {
    Scene {
        h: TALL_H,
        ..scene(name, dark, setup)
    }
}

fn scene(name: &'static str, dark: bool, setup: impl Fn(&mut App) + 'static) -> Scene {
    Scene {
        name,
        dark,
        setup: Box::new(setup),
        w: W,
        h: WINDOW_H,
        elevated: false,
        end: false,
        lang: Lang::De,
    }
}

/// The window as it opens, with administrator rights: the usual state.
fn usual(name: &'static str, dark: bool, setup: impl Fn(&mut App) + 'static) -> Scene {
    Scene {
        w: 1080,
        h: 760,
        elevated: true,
        ..scene(name, dark, setup)
    }
}

/// The disk with the given id, as an index into the window's list.
fn disk_index(app: &App, id: &str) -> usize {
    app.disks
        .iter()
        .position(|d| d.id == id)
        .expect("demo disk")
}

fn backup_folder(app: &mut App, folder: &str) {
    app.backup.folder = folder.to_string();
}

fn pick_part(app: &mut App, id: &str, n: usize) {
    let i = disk_index(app, id);
    let start = app.disks[i].partitions[n].start;
    app.backup.selection.toggle_part(&app.disks[i], start);
}

fn pick_disk(app: &mut App, id: &str) {
    let i = disk_index(app, id);
    app.backup.selection.toggle_disk(&app.disks[i]);
}

fn demo_image(app: &App) -> PathBuf {
    app.backend
        .images_in(Path::new("E:\\Abbilder"))
        .first()
        .map(|e| e.path.clone())
        .expect("demo image")
}

fn restore_with_image(app: &mut App) {
    app.page = Page::Restore;
    let img = demo_image(app);
    let backend: Arc<dyn Backend> = app.backend.clone();
    app.restore.folder_text = "E:\\Abbilder".into();
    app.restore.select_image(&backend, &img);
}

/// Linux and WinFsp show one volume at a time, so there is one to choose.
fn drive_page(app: &mut App, choose: bool) {
    let b: Arc<dyn Backend> = app.backend.clone();
    app.page = Page::Mount;
    app.mount.image_text = "E:\\Abbilder\\HD4_2026-12-23_1432.dsna".into();
    if choose {
        let what = Opening {
            image: "x".into(),
            ..Default::default()
        };
        app.mount.choose(b.volumes(&what).expect("demo volumes"));
        return;
    }
    app.mount.look(&b);
    while !app.mount.is_idle() {
        app.mount.pump(&b);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn job_step(label: &str, outcome: Outcome) -> Step {
    Step {
        label: label.into(),
        outcome,
    }
}

fn done(files: &[&str], warnings: &[&str], verify: Option<Check>) -> Outcome {
    Outcome::Done {
        report: Report {
            files: files.iter().map(PathBuf::from).collect(),
            bytes_stored: 412 * 1024 * 1024 * 1024,
            source_size: 2_000_398_934_016,
            warnings: warnings.iter().map(|s| s.to_string()).collect(),
            changes: Vec::new(),
        },
        verify,
    }
}

fn scenes() -> Vec<Scene> {
    vec![
        scene("01_sichern_leer", false, |_| {}),
        scene("02_sichern_systemdisk", false, |app| {
            pick_part(app, "HD4", 2); // C:, which brings the companion offer
        }),
        scene("03_sichern_mehrere", false, |app| {
            pick_disk(app, "HD2");
            pick_part(app, "HD5", 0);
            backup_folder(app, "E:\\Abbilder");
        }),
        scene("03b_sichern_aushaengen", false, |app| {
            pick_disk(app, "HD2");
            backup_folder(app, "E:\\Abbilder");
            start_while_mounted(app, &["/media/me/Daten", "/media/me/Fotos"]);
        }),
        scene("03c_sichern_system_eingehaengt", false, |app| {
            start_while_mounted(app, &["/"]);
        }),
        scene("04_sichern_dunkel", true, |app| {
            pick_disk(app, "HD2");
            pick_part(app, "HD5", 0);
            backup_folder(app, "E:\\Abbilder");
        }),
        tall("05_sichern_warnungen", false, |app| {
            pick_part(app, "HD4", 2);
            backup_folder(app, "D:\\Sicherung");
            app.backup.pw_on = true;
            app.backup.pw1 = "geheim".into();
            app.backup.pw2 = "geheim!".into();
            app.backup.options_open = true;
        }),
        tall("06_sichern_optionen", false, |app| {
            pick_part(app, "HD4", 2);
            backup_folder(app, "F:\\Sicherung");
            app.backup.options_open = true;
            app.backup.exclude_text = "\\pagefile.sys".into();
            app.backup.differential = true;
        }),
        scene("07_wiederherstellen_abbild", false, |app| {
            restore_with_image(app);
        }),
        tall("08_wiederherstellen_ziel", false, |app| {
            restore_with_image(app);
            app.restore.choice.target = Some(Target::Disk("HD2".into()));
        }),
        tall("09_wiederherstellen_bestaetigen", false, |app| {
            restore_with_image(app);
            app.restore.choice.target = Some(Target::Disk("HD2".into()));
            app.restore.confirm_open = true;
        }),
        scene("10_fortschritt_sichern", false, |app| {
            app.job = Some(ActiveJob::scene(
                Kind::Backup,
                Some(Phase::Backup),
                300,
                1000,
                412 * 1024 * 1024 * 1024,
            ));
        }),
        scene("11_fortschritt_wiederherstellen", true, |app| {
            app.job = Some(ActiveJob::scene(
                Kind::Restore,
                Some(Phase::Restore),
                640,
                1000,
                2_000_398_934_016,
            ));
        }),
        scene("12_ergebnis_ok", false, |app| {
            let verify = Some(Check::Passed {
                blocks: 52_000,
                without_parent: 0,
                lost_at_backup: 0,
            });
            app.job = Some(ActiveJob::finished_scene(
                Kind::Backup,
                vec![job_step(
                    "HD4 · Datenträger 3",
                    done(
                        &["E:\\Abbilder\\HD4_2026-12-23_1432.dsna"],
                        &["Die Auslagerungsdatei wurde nicht gesichert."],
                        verify,
                    ),
                )],
            ));
        }),
        scene("13_ergebnis_fehler", false, |app| {
            app.job = Some(ActiveJob::finished_scene(
                Kind::Verify,
                vec![job_step(
                    "HD4_2026-12-23_1432.dsna",
                    done(
                        &[],
                        &[],
                        Some(Check::Damaged {
                            bad: 3,
                            unreadable: 1,
                        }),
                    ),
                )],
            ));
        }),
        scene("14_ergebnis_ziel_unvollstaendig", false, |app| {
            app.job = Some(ActiveJob::finished_scene(
                Kind::Restore,
                vec![job_step(
                    "HD2_2026-12-23_1432.dsna → Kessel Portable 1TB",
                    Outcome::Incomplete {
                        target: "\\\\.\\PhysicalDrive2".into(),
                        reason: "Schreiben abgebrochen bei Block 1204 von 3650.".into(),
                    },
                )],
            ));
        }),
        scene("15_schliessen_waehrend_wiederherstellung", false, |app| {
            app.job = Some(ActiveJob::scene(
                Kind::Restore,
                Some(Phase::Restore),
                120,
                1000,
                2_000_398_934_016,
            ));
            app.dialog = Some(Dialog::Close);
        }),
        scene("16_pruefen", false, |app| {
            app.page = Page::Check;
            app.check.image_text = "E:\\Abbilder\\HD4_2026-12-23_1432.dsna".into();
        }),
        scene("17_laufwerk_partition_waehlen", false, |app| {
            drive_page(app, true)
        }),
        scene("18_laufwerk_eingebunden", true, |app| {
            drive_page(app, false)
        }),
        usual("19_ueblich_sichern", false, |app| {
            pick_part(app, "HD4", 2);
            pick_part(app, "HD5", 0);
            backup_folder(app, "E:\\Abbilder");
        }),
        usual("20_ueblich_sichern_dunkel", true, |app| {
            pick_disk(app, "HD4");
            backup_folder(app, "E:\\Abbilder");
        }),
        Scene {
            lang: Lang::En,
            ..usual("21_usual_english", false, |app| {
                pick_disk(app, "HD2");
                backup_folder(app, "D:\\Images");
            })
        },
        Scene {
            h: 2300,
            ..usual("22_ueblich_wiederherstellen", false, |app| {
                restore_with_image(app);
                app.restore.choice.fit = true;
                app.restore.choice.target = Some(Target::Disk("HD2".into()));
            })
        },
        Scene {
            end: true,
            ..usual("24_seitenende_mit_vorgang", true, |app| {
                app.job = Some(ActiveJob::scene(
                    Kind::Backup,
                    Some(Phase::Backup),
                    2,
                    100,
                    105 << 30,
                ));
            })
        },
        Scene {
            h: 1500,
            ..usual("23_ueblich_partition", true, |app| {
                restore_with_image(app);
                app.restore.choice.scope = RestoreScope::Partition(3);
            })
        },
    ]
}

#[test]
fn render_all_scenes() {
    let dir = std::env::var_os("DSNAP_RENDER_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("dsnap-render"));
    fs::create_dir_all(&dir).expect("render folder");
    for s in scenes() {
        crate::demo::ELEVATED.set(s.elevated);
        crate::i18n::set(s.lang);
        let mut app = App::new(Arc::new(DemoBackend));
        app.dark = Some(s.dark);
        (s.setup)(&mut app);
        let rgb = frame(&mut app, s.dark, s.w, s.h, s.end);
        let first = rgb[0];
        assert!(
            rgb.iter().any(|&b| b != first),
            "{} painted nothing",
            s.name
        );
        write_png(&dir.join(format!("{}.png", s.name)), &rgb, s.w, s.h);
    }
}

/// After reading the disks again `HD2` may be another device: a restore must
/// not go on with the old choice, and a backup only with the same disk.
#[test]
fn a_new_list_of_disks_drops_what_was_picked_by_name() {
    let mut app = App::new(Arc::new(DemoBackend));
    restore_with_image(&mut app);
    pick_disk(&mut app, "HD2");
    pick_part(&mut app, "HD4", 2);
    app.restore.choice.target = Some(Target::Disk("HD2".into()));
    app.restore.confirm_open = true;

    let mut disks = app.disks.clone();
    let other = disks.iter().position(|d| d.id == "HD2").expect("demo disk");
    disks[other].serial = Some("another one".into());
    app.set_disks(disks);

    assert_eq!(app.restore.choice.target, None);
    assert!(!app.restore.confirm_open);
    assert!(app.backup.selection.pick("HD2").is_none());
    assert!(app.backup.selection.pick("HD4").is_some());

    // The same list again: the source stays, the target does not.
    app.restore.choice.target = Some(Target::Disk("HD2".into()));
    let same = app.disks.clone();
    app.set_disks(same);
    assert_eq!(app.restore.choice.target, None);
    assert!(app.backup.selection.pick("HD4").is_some());
}

/// Clicks at a place in the window, in points, as a mouse would.
fn click(app: &mut App, ctx: &egui::Context, x: f32, y: f32) {
    let pos = Pos2::new(x, y);
    let press = |pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    for events in [
        vec![],
        vec![egui::Event::PointerMoved(pos)],
        vec![press(true)],
        vec![press(false)],
        vec![],
    ] {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 760.0))),
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |c| app.ui(c, false));
    }
}

/// The window as it opens: clicks on the first disk do what its boxes say.
/// The places are those of the picture `19_ueblich_sichern`.
#[test]
fn clicks_on_a_disk_pick_its_partitions_and_the_whole() {
    crate::demo::ELEVATED.set(true);
    let mut app = App::new(Arc::new(DemoBackend));
    let ctx = egui::Context::default();
    theme::install_fonts(&ctx);
    let disk = app.disks[0].clone();
    let windows = disk.partitions[2].start;

    click(&mut app, &ctx, 400.0, 230.0); // the box of C:
    assert!(app.backup.selection.part_selected(&disk, windows));
    assert!(!app
        .backup
        .selection
        .part_selected(&disk, disk.partitions[0].start));
    assert!(!app.backup.selection.disk_selected(&disk));

    click(&mut app, &ctx, 1040.0, 162.0); // the tick of the whole disk
    assert!(app.backup.selection.disk_selected(&disk));
    click(&mut app, &ctx, 1040.0, 162.0);
    assert!(app.backup.selection.pick(&disk.id).is_none());

    click(&mut app, &ctx, 1012.0, 79.0); // read the disks again
    assert!(app.reload.is_some() || app.disks.len() == 6);

    click(&mut app, &ctx, 310.0, 24.0); // the next page
    assert_eq!(app.page, Page::Restore);
}

#[test]
fn file_names_are_not_kept_across_a_run() {
    let mut app = App::new(Arc::new(DemoBackend));
    backup_folder(&mut app, r"E:\Abbilder");
    pick_part(&mut app, "HD4", 2);
    let ctx = egui::Context::default();
    theme::install_fonts(&ctx);
    let step = |app: &mut App| {
        let _ = ctx.run(egui::RawInput::default(), |c| app.ui(c, false));
    };
    step(&mut app);
    assert!(app.backup.keeps_names());
    app.start(crate::job::JobSpec::Backup {
        steps: Vec::new(),
        verify_after: false,
    });
    assert!(app.running());
    step(&mut app);
    assert!(!app.backup.keeps_names());
}

/// Press "start" for a backup of one disk, with these of it mounted.
fn start_while_mounted(app: &mut App, at: &[&'static str]) {
    let step = crate::job::BackupStep {
        label: "Demo".into(),
        source: "HD2".into(),
        image: PathBuf::from("image.dsna"),
        opts: Default::default(),
        bytes_total: 0,
        verify_parent: None,
        unmount: Vec::new(),
    };
    crate::demo::MOUNTED.set(at.to_vec());
    app.start_or_ask(crate::job::JobSpec::Backup {
        steps: vec![step],
        verify_after: false,
    });
    crate::demo::MOUNTED.set(Vec::new());
}

#[test]
fn a_backup_of_mounted_drives_asks_first() {
    let mut app = App::new(Arc::new(DemoBackend));
    start_while_mounted(&mut app, &["/media/me/Daten"]);
    assert_eq!(app.dialog, Some(Dialog::Unmount));
    assert!(app.job.is_none(), "nothing starts before the answer");
    let waiting = app.waiting.take().expect("waiting");
    assert!(waiting.refusal().is_none());
    let crate::job::JobSpec::Backup { steps, .. } = waiting.agreed() else {
        panic!("not a backup");
    };
    assert_eq!(steps[0].unmount, ["/media/me/Daten"]);

    // With nothing mounted the job starts at once.
    let mut app = App::new(Arc::new(DemoBackend));
    start_while_mounted(&mut app, &[]);
    assert_eq!(app.dialog, None);
    assert!(app.job.is_some());
}

#[test]
fn the_running_system_and_the_target_are_not_offered_for_unmounting() {
    let mut app = App::new(Arc::new(DemoBackend));
    start_while_mounted(&mut app, &["/media/me/Daten", "/"]);
    assert!(app.waiting.as_ref().expect("waiting").refusal().is_some());

    // The image would be written to a drive that has to go.
    let dir = tempfile::tempdir().expect("temp dir");
    let real = dir.path().canonicalize().expect("real path");
    let mut app = App::new(Arc::new(DemoBackend));
    start_while_mounted(&mut app, &["/media/me/Daten"]);
    let mut waiting = app.waiting.take().expect("waiting");
    waiting.mounted[0][0].at = real.to_string_lossy().into_owned();
    let crate::job::JobSpec::Backup { steps, .. } = &mut waiting.spec else {
        panic!("not a backup");
    };
    steps[0].image = real.join("image.dsna");
    assert!(waiting.refusal().is_some());
}
