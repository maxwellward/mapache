//! The analysis module's tab: how good the data is in an area (all, the
//! view, the selection), measured on request. The overview (objects,
//! those with problems, untagged, age, editors), the issues by code, and
//! per ontology class how complete its objects are and which keys they
//! lack. A click on a number selects the objects behind it. Coverage
//! gaps: places where something is probably not mapped yet, gone through
//! one by one.

use eframe::egui::{self, RichText};
use mapache_core::{BBox, DataSet, Prim};
use mapache_editor::{ActionCall, Editor};

use crate::i18n::{tr, trf, trn, trnf};
use crate::icons;
use crate::ontology_ui::count;

/// What a measure or a check looks at (Analysis and Conformance).
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Area {
    #[default]
    All,
    View,
    Selection,
    /// Inside an area: a closed way, a multipolygon or a boundary.
    Inside(Prim),
}

/// What a measure in the background sends back.
struct Measured {
    summary: mapache_mod_analysis::Summary,
    objects: Vec<Prim>,
    issues: Vec<mapache_validator::Issue>,
    /// The data's generation it was measured on.
    generation: u64,
}

/// A measure or a search running in the background, on a copy of the
/// data, so the window keeps answering.
struct Running<T> {
    work: crate::loader::Pending<T>,
    /// Started by a UI check's variable (finish its set-up when done).
    auto: bool,
}

impl<T: Send + 'static> Running<T> {
    /// Its answer, once; an error if the work ended without one.
    fn poll(&mut self) -> Option<Result<T, String>> {
        self.work.poll()
    }
}

/// Run `f` on another thread; its answer comes back by `Running::poll`.
fn spawn<T: Send + 'static>(ctx: &egui::Context, auto: bool, f: impl FnOnce() -> T + Send + 'static) -> Running<T> {
    Running { work: crate::loader::Pending::spawn(ctx, f), auto }
}

/// What the map's grid shows (None: no grid).
#[derive(Clone, PartialEq, Default)]
pub enum MapMeasure {
    #[default]
    None,
    Objects,
    Problems,
    /// Every profile, or one pack's class.
    Incomplete(Option<(String, String)>),
    Untagged,
    Age,
    Editors,
}

/// The coverage rules offered.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum GapRule {
    #[default]
    EmptyResidential,
    BuildingsWithoutAddress,
    StreetsWithoutAddresses,
    Reference,
}

impl GapRule {
    fn name(self) -> String {
        match self {
            GapRule::EmptyResidential => tr("Residential areas without buildings").to_string(),
            GapRule::BuildingsWithoutAddress => tr("Buildings without an address by a named street").to_string(),
            GapRule::StreetsWithoutAddresses => tr("Named streets without addresses").to_string(),
            GapRule::Reference => tr("A reference layer's features not in OSM").to_string(),
        }
    }

    /// The default distance (metres), where the rule has one.
    fn within(self) -> Option<f64> {
        match self {
            GapRule::EmptyResidential => None,
            GapRule::BuildingsWithoutAddress => Some(50.0),
            GapRule::StreetsWithoutAddresses => Some(100.0),
            GapRule::Reference => Some(10.0),
        }
    }
}

/// Coverage gaps: the rule's settings and the places found.
struct Gaps {
    rule: GapRule,
    within: f64,
    layer: usize,
    query: String,
    /// The places, and the data's generation they were found for.
    found: Option<(Vec<mapache_mod_analysis::coverage::Candidate>, u64)>,
    /// The place being looked at.
    at: usize,
    error: Option<String>,
    /// A search running: the places, or why there are none.
    running: Option<Running<(Result<Vec<mapache_mod_analysis::coverage::Candidate>, String>, u64)>>,
}

impl Default for Gaps {
    fn default() -> Self {
        Gaps { rule: GapRule::default(), within: 50.0, layer: 0, query: "building".into(), found: None, at: 0, error: None, running: None }
    }
}

pub struct AnalysisTab {
    area: Area,
    /// The last measures, and the data's generation, the area and the
    /// enabled packs they were for.
    result: Option<(mapache_mod_analysis::Summary, u64, Area, usize)>,
    /// What they were measured on: the objects and the whole data's issues.
    measured: Option<(Vec<Prim>, Vec<mapache_validator::Issue>)>,
    map: MapMeasure,
    zoom: u8,
    /// The grid, following edits (only changed cells measured again).
    live: Option<mapache_mod_analysis::grid::LiveGrid>,
    /// Its latest state, drawn on the map.
    pub grid: Option<std::sync::Arc<mapache_mod_analysis::grid::Grid>>,
    grid_error: Option<String>,
    /// The area the grid was made for.
    grid_area: Option<mapache_mod_analysis::grid::Area>,
    gaps: Gaps,
    /// A measure running, for the area and packs it was asked for.
    running: Option<(Running<Measured>, Area, usize, mapache_mod_analysis::grid::Area)>,
    /// The places found, drawn on the map, and the one looked at.
    pub gap_marks: Option<(std::sync::Arc<Vec<BBox>>, usize)>,
    /// The layer all of it is about (its uid): another layer active, it
    /// goes (objects are indices into one layer's data).
    layer: Option<u64>,
}

impl Default for AnalysisTab {
    fn default() -> Self {
        AnalysisTab { area: Area::All, result: None, measured: None, map: MapMeasure::None, zoom: 16, live: None, grid: None, grid_error: None, grid_area: None, gaps: Gaps::default(), running: None, gap_marks: None, layer: None }
    }
}

/// A grid cell's value as read: a share in %, a count, an age.
pub fn grid_value(m: &mapache_mod_analysis::grid::Measure, v: f64) -> String {
    use mapache_mod_analysis::grid::Measure as M;
    match m {
        M::Problems | M::Incomplete { .. } => format!("{:.0} %", v * 100.0),
        M::Age => span(v as u32),
        M::Objects | M::Untagged | M::Editors => format!("{v:.0}"),
    }
}

/// The five steps' colours, light to dark: one blue ramp (sequential;
/// darker is more to do).
pub const STEPS: [[u8; 3]; 5] = [[0xb7, 0xd3, 0xf6], [0x6d, 0xa7, 0xec], [0x39, 0x87, 0xe5], [0x1c, 0x5c, 0xab], [0x0d, 0x36, 0x6b]];

/// Build the grid for the chosen measure from what was measured.
fn rebuild_grid(t: &mut AnalysisTab, ds: &DataSet, packs: &[std::sync::Arc<mapache_mod_ontology::Compiled>], ignored: impl Fn(&mapache_validator::Issue) -> bool) {
    use mapache_mod_analysis::grid::Measure as M;
    t.grid_error = None;
    let measure = match &t.map {
        MapMeasure::None => {
            t.grid = None;
            return;
        }
        MapMeasure::Objects => M::Objects,
        MapMeasure::Problems => M::Problems,
        MapMeasure::Incomplete(c) => M::Incomplete { pack: c.as_ref().map(|x| x.0.clone()), class: c.as_ref().map(|x| x.1.clone()) },
        MapMeasure::Untagged => M::Untagged,
        MapMeasure::Age => M::Age,
        MapMeasure::Editors => M::Editors,
    };
    let (Some((_, issues)), Some(area)) = (&t.measured, &t.grid_area) else { return };
    match mapache_mod_analysis::grid::LiveGrid::new(ds, area.clone(), t.zoom, measure, packs, issues.clone(), ignored) {
        Ok(g) => {
            t.grid = Some(g.grid());
            t.live = Some(g);
        }
        Err(e) => {
            t.grid = None;
            t.live = None;
            t.grid_error = Some(e);
        }
    }
}

/// Keep the grid up with the data (called every frame; cheap when
/// nothing changed).
/// Forget what was measured on another layer than the active one.
fn on_layer(t: &mut AnalysisTab, layer: Option<u64>) {
    if t.layer == layer {
        return;
    }
    let (map, zoom) = (t.map.clone(), t.zoom);
    *t = AnalysisTab { map, zoom, layer, ..AnalysisTab::default() };
}

pub fn follow(t: &mut AnalysisTab, editor: &Editor) {
    on_layer(t, editor.layer().map(|l| l.uid));
    let (Some(live), Some(l)) = (t.live.as_mut(), editor.layer()) else { return };
    let packs = mapache_mod_ontology::enabled();
    match live.update(&l.ds, &packs, |i| mapache_mod_analysis::ignored_by(&l.ds, &editor.ignored, i)) {
        Ok(true) => t.grid = Some(live.grid()),
        Ok(false) => {}
        Err(e) => {
            t.grid = None;
            t.live = None;
            t.grid_error = Some(e);
        }
    }
}

fn objects(ds: &DataSet, area: Area, view: BBox, selection: &[Prim]) -> Vec<Prim> {
    match area {
        Area::All => mapache_mod_analysis::measure::all(ds),
        Area::View => mapache_mod_analysis::in_bbox(ds, &view),
        Area::Selection => mapache_mod_analysis::measured(ds, selection.iter().copied()),
        Area::Inside(a) if ds.is_live(a) => mapache_mod_analysis::inside(ds, a),
        Area::Inside(_) => Vec::new(),
    }
}

/// The buttons for all the data, the view and the selection.
pub fn pick_area(ui: &mut egui::Ui, area: &mut Area) {
    for (a, name) in [(Area::All, tr("All data")), (Area::View, tr("The view")), (Area::Selection, tr("The selection"))] {
        if ui.add(egui::Button::selectable(*area == a, name)).clicked() {
            *area = a;
        }
    }
}

/// An area's name for its button: its name or ref, else its id.
fn area_name(ds: &DataSet, a: Prim) -> String {
    ds.label(a)
}

impl AnalysisTab {
    /// Whether something runs in the background (UI checks wait for it).
    pub fn busy(&self) -> bool {
        self.running.is_some() || self.gaps.running.is_some()
    }
}

/// A time span read at a glance: days, then months, then years.
fn span(days: u32) -> String {
    match days {
        d if d < 60 => trn("{n} day", "{n} days", d as usize),
        d if d < 730 => trn("{n} month", "{n} months", (d as f64 / 30.44).round() as usize),
        d => trn("{n} year", "{n} years", (d as f64 / 365.25).round() as usize),
    }
}

pub fn tab(ui: &mut egui::Ui, t: &mut AnalysisTab, editor: &Editor, view: BBox, calls: &mut Vec<ActionCall>, hover: &mut Vec<Prim>) {
    crate::theme::panel_title(ui, tr("Analysis"), |_| {});
    on_layer(t, editor.layer().map(|l| l.uid));
    let Some(l) = editor.layer() else {
        ui.label(RichText::new(tr("No data")).weak());
        return;
    };
    let ds = &l.ds;
    ui.horizontal_wrapped(|ui| {
        pick_area(ui, &mut t.area);
        // Inside an area: the one chosen, or the selected one.
        let chosen = match t.area {
            Area::Inside(a) if ds.is_live(a) => Some(a),
            _ => None,
        };
        let selected = match l.selection.as_slice() {
            [a] if mapache_mod_analysis::is_area(ds, *a) => Some(*a),
            _ => None,
        };
        if let Some(a) = chosen.or(selected) {
            let tip = tr("Only what lies inside this area (a boundary, a multipolygon, a closed way): select one to choose it");
            if ui.add(egui::Button::selectable(chosen == Some(a), trf("Inside {name}", &[("name", &area_name(ds, a))]))).on_hover_text(tip).clicked() {
                t.area = Area::Inside(a);
            }
            // Another area selected since: offered too.
            if let (Some(c), Some(s)) = (chosen, selected)
                && c != s
            {
                if ui.add(egui::Button::selectable(false, trf("Inside {name}", &[("name", &area_name(ds, s))]))).on_hover_text(tip).clicked() {
                    t.area = Area::Inside(s);
                }
            }
        }
    });
    let packs = mapache_mod_ontology::enabled();
    let packs_key = std::sync::Arc::as_ptr(&packs) as usize;
    let onto = editor.modules().any(|(m, on)| m.id == "ontology" && on);
    if !onto || packs.is_empty() {
        ui.label(crate::theme::hint(tr("Completeness needs the Ontologies module and a pack with profiles, such as Mapping basics (Settings → Modules → Ontologies).")));
    }
    let stale = t.result.as_ref().is_some_and(|(_, generation, area, pk)| *generation != ds.generation() || *area != t.area || *pk != packs_key);
    // A measure finished in the background.
    if let Some((got, area, pk, grid_area)) = t.running.as_mut().and_then(|(run, area, pk, ga)| run.poll().map(|m| (m, *area, *pk, ga.clone()))) {
        let auto = t.running.take().is_some_and(|(run, ..)| run.auto);
        let m = match got {
            Ok(m) => m,
            Err(e) => {
                t.grid_error = Some(e);
                return;
            }
        };
        t.result = Some((m.summary, m.generation, area, pk));
        t.grid_area = Some(grid_area);
        t.measured = Some((m.objects, m.issues));
        // UI checks (MAPACHE_ANALYSIS_MAP=objects|problems|incomplete|untagged|age|editors).
        if auto {
            t.map = match std::env::var("MAPACHE_ANALYSIS_MAP").as_deref() {
                Ok("objects") => MapMeasure::Objects,
                Ok("problems") => MapMeasure::Problems,
                Ok("incomplete") => MapMeasure::Incomplete(None),
                Ok("untagged") => MapMeasure::Untagged,
                Ok("age") => MapMeasure::Age,
                Ok("editors") => MapMeasure::Editors,
                _ => t.map.clone(),
            };
        }
        rebuild_grid(t, ds, &packs, |i| mapache_mod_analysis::ignored_by(ds, &editor.ignored, i));
    }
    ui.horizontal(|ui| {
        // UI checks (MAPACHE_ANALYSIS): measured once without a click.
        let auto = t.result.is_none() && t.running.is_none() && std::env::var_os("MAPACHE_ANALYSIS").is_some();
        let clicked = ui.add_enabled(t.running.is_none(), egui::Button::new(icons::with("gauge", tr("Analyse")))).on_hover_text(tr("Measure the area; the whole data is checked for issues first")).clicked();
        if clicked || auto {
            // Measured on a copy of the data, in the background.
            let copy = ds.copy_for_reading();
            let (area, selection, ignored, packs) = (t.area, l.selection.clone(), editor.ignored.clone(), packs.clone());
            let grid_area = match t.area {
                Area::All => mapache_mod_analysis::grid::Area::All,
                Area::View => mapache_mod_analysis::grid::Area::Box(view),
                Area::Selection => mapache_mod_analysis::grid::Area::These(l.selection.clone()),
                Area::Inside(a) => mapache_mod_analysis::grid::Area::Inside(a),
            };
            let run = spawn(ui.ctx(), auto, move || {
                let ds = copy;
                let objects = objects(&ds, area, view, &selection);
                let issues = mapache_mod_analysis::all_issues(&ds);
                let summary = mapache_mod_analysis::measure::summary(&ds, &objects, &packs, &issues, |i| mapache_mod_analysis::ignored_by(&ds, &ignored, i));
                Measured { summary, objects, issues, generation: ds.generation() }
            });
            t.running = Some((run, t.area, packs_key, grid_area));
        }
        if t.running.is_some() {
            ui.spinner();
            ui.label(crate::theme::hint(tr("Analysing…")));
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
        } else if stale {
            ui.label(crate::theme::hint(tr("The data, the area or the packs changed: analyse again")));
        }
    });
    if t.result.is_none() {
        gaps(ui, t, editor, view, calls, hover);
        return;
    }
    // Export: the measures as files (the action measures again, so the
    // files say what the data is now).
    ui.menu_button(icons::with("file-output", tr("Export")), |ui| {
        let area = match &t.grid_area {
            Some(mapache_mod_analysis::grid::Area::Box(b)) => serde_json::json!(b.swne()),
            Some(mapache_mod_analysis::grid::Area::These(_)) => serde_json::json!("selection"),
            Some(mapache_mod_analysis::grid::Area::Inside(a)) => serde_json::json!({ "inside": ds.osm_id(*a).to_string() }),
            _ => serde_json::json!("all"),
        };
        let measure: Option<serde_json::Value> = match &t.map {
            MapMeasure::None => None,
            MapMeasure::Objects => Some(serde_json::json!({ "measure": "objects" })),
            MapMeasure::Problems => Some(serde_json::json!({ "measure": "problems" })),
            MapMeasure::Incomplete(None) => Some(serde_json::json!({ "measure": "incomplete" })),
            MapMeasure::Incomplete(Some((pk, cl))) => Some(serde_json::json!({ "measure": "incomplete", "pack": pk, "class": cl })),
            MapMeasure::Untagged => Some(serde_json::json!({ "measure": "untagged" })),
            MapMeasure::Age => Some(serde_json::json!({ "measure": "age" })),
            MapMeasure::Editors => Some(serde_json::json!({ "measure": "editors" })),
        };
        let mut export = |name: &str, ext: &str, filter: &str, grid: bool| {
            let Some(path) = rfd::FileDialog::new().set_file_name(format!("{name}.{ext}")).add_filter(filter, &[ext]).save_file() else { return };
            let mut p = serde_json::json!({ "path": path.to_string_lossy(), "format": ext, "area": area });
            if grid && let (Some(m), Some(obj)) = (&measure, p.as_object_mut()) {
                if let Some(mo) = m.as_object() {
                    obj.extend(mo.clone());
                }
                obj.insert("zoom".into(), serde_json::json!(t.zoom));
            }
            calls.push(ActionCall::new("analysis.export", p));
        };
        if ui.button(tr("Summary (JSON)")).clicked() {
            export("analysis", "json", "JSON", true);
            ui.close();
        }
        if ui.button(tr("Completeness by class and key (CSV)")).clicked() {
            export("completeness", "csv", "CSV", false);
            ui.close();
        }
        if measure.is_some() {
            if ui.button(tr("The grid (GeoJSON)")).clicked() {
                export("analysis-grid", "geojson", "GeoJSON", true);
                ui.close();
            }
            if ui.button(tr("The grid (CSV)")).clicked() {
                export("analysis-grid", "csv", "CSV", true);
                ui.close();
            }
        }
    });
    // On the map: a grid of one measure.
    crate::theme::section_title(ui, tr("On the map"), None, |_| {});
    let mut changed = false;
    let profiles: Vec<(String, String, String)> = t.result.as_ref().map(|(s, ..)| s.profiles.iter().map(|r| (r.pack.clone(), r.class.clone(), r.label.clone())).collect()).unwrap_or_default();
    let label = |m: &MapMeasure| -> String {
        match m {
            MapMeasure::None => tr("Nothing").to_string(),
            MapMeasure::Objects => tr("Objects").to_string(),
            MapMeasure::Problems => tr("With problems").to_string(),
            MapMeasure::Incomplete(None) => tr("Incomplete (every class)").to_string(),
            MapMeasure::Incomplete(Some((pk, cl))) => trf("Incomplete: {class}", &[("class", &profiles.iter().find(|x| &x.0 == pk && &x.1 == cl).map(|x| x.2.clone()).unwrap_or_else(|| cl.clone()))]),
            MapMeasure::Untagged => tr("Untagged").to_string(),
            MapMeasure::Age => tr("Age").to_string(),
            MapMeasure::Editors => tr("Editors").to_string(),
        }
    };
    ui.horizontal(|ui| {
        egui::ComboBox::from_id_salt("analysis_map").selected_text(label(&t.map)).show_ui(ui, |ui| {
            let mut choices = vec![MapMeasure::None, MapMeasure::Objects, MapMeasure::Problems, MapMeasure::Incomplete(None)];
            choices.extend(profiles.iter().map(|(pk, cl, _)| MapMeasure::Incomplete(Some((pk.clone(), cl.clone())))));
            choices.extend([MapMeasure::Untagged, MapMeasure::Age, MapMeasure::Editors]);
            for c in choices {
                let text = label(&c);
                if ui.selectable_label(t.map == c, text).clicked() && t.map != c {
                    t.map = c;
                    changed = true;
                }
            }
        });
        for z in [15u8, 16, 17] {
            if ui.add(egui::Button::selectable(t.zoom == z, format!("z{z}"))).on_hover_text(tr("Cell size: map tiles at this zoom (z15 about 1 km, z16 600 m, z17 300 m)")).clicked() && t.zoom != z {
                t.zoom = z;
                changed = true;
            }
        }
    });
    if changed {
        rebuild_grid(t, ds, &packs, |i| mapache_mod_analysis::ignored_by(ds, &editor.ignored, i));
    }
    if let Some(e) = &t.grid_error {
        ui.label(crate::theme::hint(crate::i18n::tr_msg(e)));
    }
    if let Some(g) = &t.grid {
        // The legend: each step's colour and where it starts.
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = crate::theme::space::XS;
            for (i, c) in STEPS.iter().enumerate() {
                let from = if i == 0 { None } else { Some(g.breaks[i - 1]) };
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = crate::theme::space::XS;
                    ui.label(RichText::new("■").color(crate::theme::rgb(*c)));
                    ui.label(crate::theme::hint(match from {
                        None => trf("under {v}", &[("v", &grid_value(&g.measure, g.breaks[0]))]),
                        Some(v) => format!("≥ {}", grid_value(&g.measure, v)),
                    }));
                });
            }
        });
        let darker = match g.measure {
            mapache_mod_analysis::grid::Measure::Objects => tr("Darker: more objects."),
            mapache_mod_analysis::grid::Measure::Editors => tr("Darker: more people edited last."),
            _ => tr("Darker: more to do."),
        };
        ui.label(crate::theme::hint(format!("{} {} {}", trn("{n} cell.", "{n} cells.", g.cells.len()), darker, tr("Click an empty spot of a cell to select its objects."))));
        ui.label(crate::theme::hint(tr("The grid follows your edits; the overview and lists wait for Analyse.")));
    }
    // Out while the scroll area lends the tab to the gaps section.
    let Some(result) = t.result.take() else { return };
    let s = &result.0;
    egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
        // Overview.
        crate::theme::section_title(ui, tr("Overview"), None, |_| {});
        ui.label(trn("{n} object", "{n} objects", s.objects));
        ui.horizontal_wrapped(|ui| {
            count(ui, trnf("{n} with problems", "{n} with problems", s.with_problems.len(), &[]), tr("Select them"), true, &s.with_problems, ds, calls, hover);
            ui.label(crate::theme::hint(trf("{rate} % have an error or warning", &[("rate", &format!("{:.1}", s.issue_rate()))])));
        });
        if !s.untagged.is_empty() {
            count(ui, trn("{n} untagged way or relation", "{n} untagged ways and relations", s.untagged.len()), tr("Select them"), true, &s.untagged, ds, calls, hover);
        }
        if s.objects > s.age.unknown {
            ui.label(crate::theme::hint(trf("Last edited: half within {median}, 90 % within {p90}", &[("median", &span(s.age.median_days)), ("p90", &span(s.age.p90_days))])));
        }
        ui.label(crate::theme::hint(trn("{n} person edited it last", "{n} people edited it last", s.editors)));

        // Issues by code.
        if !s.issues.is_empty() {
            crate::theme::section_title(ui, tr("Issues"), Some(s.issues.iter().map(|r| r.count).sum()), |_| {});
            for r in &s.issues {
                egui::Sides::new().shrink_left().show(
                    ui,
                    |ui| {
                        let (icon, color) = crate::theme::severity(ui, r.severity);
                        ui.label(RichText::new(icons::icon(icon)).color(color));
                        ui.add(egui::Label::new(crate::i18n::tr_msg(&r.title)).truncate());
                    },
                    |ui| count(ui, r.count.to_string(), tr("Select them"), true, &r.objects, ds, calls, hover),
                );
            }
        }

        // Completeness by profile.
        if !s.profiles.is_empty() {
            crate::theme::section_title(ui, tr("Completeness"), None, |_| {});
            ui.label(crate::theme::hint(tr("Per ontology class: how many of the keys its objects should carry they have.")));
            let mut pack = "";
            for r in &s.profiles {
                if r.pack != pack {
                    pack = &r.pack;
                    ui.add_space(crate::theme::space::S);
                    ui.label(RichText::new(&r.pack_name).strong());
                }
                ui.horizontal(|ui| {
                    ui.add(egui::Label::new(&r.label).truncate());
                    count(ui, trf("{done} of {n} complete", &[("done", &r.complete.len()), ("n", &r.objects.len())]), tr("Select them"), false, &r.objects, ds, calls, hover);
                });
                ui.add(egui::ProgressBar::new(r.completeness as f32).desired_height(6.0));
                let lacking: Vec<_> = r.keys.iter().filter(|k| !k.missing.is_empty()).take(8).collect();
                if !lacking.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = crate::theme::space::XS;
                        for k in lacking {
                            let text = if k.counts { format!("{} {}", k.key, k.missing.len()) } else { format!("({}) {}", k.key, k.missing.len()) };
                            count(ui, text, &trf("Objects without {key}: select them", &[("key", &k.key)]), true, &k.missing, ds, calls, hover);
                        }
                    });
                }
                ui.add_space(crate::theme::space::XS);
            }
        }
        gaps(ui, t, editor, view, calls, hover);
    });
    t.result = Some(result);
}

/// Coverage gaps: pick a rule, find the places, go through them.
fn gaps(ui: &mut egui::Ui, t: &mut AnalysisTab, editor: &Editor, view: BBox, calls: &mut Vec<ActionCall>, hover: &mut Vec<Prim>) {
    let Some(l) = editor.layer() else { return };
    let ds = &l.ds;
    let g = &mut t.gaps;
    crate::theme::section_title(ui, tr("Coverage gaps"), None, |_| {});
    ui.label(crate::theme::hint(tr("Places where something is probably not mapped yet: to check, never issues.")));
    let mut changed = false;
    egui::ComboBox::from_id_salt("analysis_gaps").selected_text(g.rule.name()).width(ui.available_width().min(320.0)).show_ui(ui, |ui| {
        for r in [GapRule::EmptyResidential, GapRule::BuildingsWithoutAddress, GapRule::StreetsWithoutAddresses, GapRule::Reference] {
            if ui.selectable_label(g.rule == r, r.name()).clicked() && g.rule != r {
                g.rule = r;
                g.within = r.within().unwrap_or(g.within);
                changed = true;
            }
        }
    });
    if g.rule == GapRule::Reference {
        let refs = editor.references();
        if refs.is_empty() {
            ui.label(crate::theme::hint(tr("Open a reference layer first (File → Open Reference Layer…).")));
        } else {
            g.layer = g.layer.min(refs.len() - 1);
            ui.horizontal(|ui| {
                ui.label(tr("Layer"));
                egui::ComboBox::from_id_salt("analysis_gaps_layer").selected_text(refs[g.layer].name.as_str()).show_ui(ui, |ui| {
                    for (i, r) in refs.iter().enumerate() {
                        changed |= ui.selectable_value(&mut g.layer, i, r.name.as_str()).changed();
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.label(tr("Answered by"));
                changed |= ui.add(egui::TextEdit::singleline(&mut g.query).desired_width(160.0)).on_hover_text(tr("The OSM objects that answer a feature, in search syntax: building, highway, amenity=bench…")).changed();
            });
        }
    }
    if g.rule.within().is_some() {
        ui.horizontal(|ui| {
            ui.label(tr("Within"));
            changed |= ui.add(egui::DragValue::new(&mut g.within).range(1.0..=1000.0).speed(1.0).suffix(" m")).changed();
        });
    }
    if changed {
        g.found = None;
        g.error = None;
        t.gap_marks = None;
    }
    // A search finished in the background.
    if let Some(got) = g.running.as_mut().and_then(Running::poll) {
        g.running = None;
        let (answer, generation) = got.unwrap_or_else(|e| (Err(e), 0));
        match answer {
            Ok(found) => {
                t.gap_marks = Some((std::sync::Arc::new(found.iter().map(|c| c.bbox).collect()), 0));
                g.found = Some((found, generation));
                g.at = 0;
                g.error = None;
            }
            Err(e) => {
                g.found = None;
                g.error = Some(e);
                t.gap_marks = None;
            }
        }
    }
    let stale = g.found.as_ref().is_some_and(|(_, generation)| *generation != ds.generation());
    ui.horizontal(|ui| {
        // UI checks (MAPACHE_ANALYSIS_GAPS=empty_residential|…): found once without a click.
        let auto = g.found.is_none() && g.error.is_none() && g.running.is_none() && std::env::var_os("MAPACHE_ANALYSIS_GAPS").is_some();
        if auto {
            g.rule = match std::env::var("MAPACHE_ANALYSIS_GAPS").as_deref() {
                Ok("buildings_without_address") => GapRule::BuildingsWithoutAddress,
                Ok("streets_without_addresses") => GapRule::StreetsWithoutAddresses,
                Ok("reference") => GapRule::Reference,
                _ => GapRule::EmptyResidential,
            };
            g.within = g.rule.within().unwrap_or(g.within);
        }
        let clicked = ui.add_enabled(g.running.is_none(), egui::Button::new(icons::with("scan-search", tr("Find")))).on_hover_text(tr("Look for these places in the area chosen above")).clicked();
        if clicked || auto {
            use mapache_mod_analysis::coverage::Heuristic as H;
            // The reference layer compared goes along as the only one.
            let layer = g.layer;
            let refs: Vec<mapache_editor::ReferenceLayer> = match (g.rule, editor.references().get(layer)) {
                (GapRule::Reference, Some(r)) => vec![mapache_editor::ReferenceLayer { uid: r.uid, name: r.name.clone(), path: r.path.clone(), data: r.data.clone(), visible: r.visible, task: None }],
                _ => Vec::new(),
            };
            let h = match g.rule {
                GapRule::EmptyResidential => H::EmptyResidential,
                GapRule::BuildingsWithoutAddress => H::BuildingsWithoutAddress { within: g.within },
                GapRule::StreetsWithoutAddresses => H::StreetsWithoutAddresses { within: g.within },
                GapRule::Reference => H::Reference { layer: 0, query: g.query.clone(), within: g.within },
            };
            let copy = ds.copy_for_reading();
            let (area, selection) = (t.area, l.selection.clone());
            g.running = Some(spawn(ui.ctx(), auto, move || {
                let ds = copy;
                let objs = objects(&ds, area, view, &selection);
                let found = mapache_mod_analysis::coverage::find(&ds, &objs, &h, &refs).map(|mut v| {
                    for c in &mut v {
                        if let Some(f) = &mut c.feature {
                            f.0 = layer;
                        }
                    }
                    v
                });
                (found, ds.generation())
            }));
        }
        if g.running.is_some() {
            ui.spinner();
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
        } else if stale {
            ui.label(crate::theme::hint(tr("The data changed: find again")));
        }
    });
    if let Some(e) = &g.error {
        ui.label(crate::theme::hint(crate::i18n::tr_msg(e)));
    }
    let Some((found, _)) = &g.found else { return };
    if found.is_empty() {
        ui.label(crate::theme::hint(tr("None found.")));
        return;
    }
    let mut go: Option<usize> = None;
    ui.horizontal_wrapped(|ui| {
        ui.label(trn("{n} place", "{n} places", found.len()));
        if ui.add_enabled(g.at > 0, egui::Button::new(icons::icon("chevron-left")).small()).on_hover_text(tr("Previous")).clicked() {
            go = Some(g.at - 1);
        }
        let r = ui.add(egui::Button::new(trf("{i} of {n}", &[("i", &(g.at + 1)), ("n", &found.len())])).small().frame(false)).on_hover_text(tr("Go to it"));
        if r.hovered() {
            *hover = found[g.at].prims.clone();
        }
        if r.clicked() {
            go = Some(g.at);
        }
        if ui.add_enabled(g.at + 1 < found.len(), egui::Button::new(icons::icon("chevron-right")).small()).on_hover_text(tr("Next")).clicked() {
            go = Some(g.at + 1);
        }
        let all: Vec<Prim> = found.iter().flat_map(|c| c.prims.iter().copied()).collect();
        if !all.is_empty() {
            count(ui, tr("Select all").to_string(), tr("Select the objects of every place"), true, &all, ds, calls, hover);
        }
    });
    if let Some(i) = go {
        g.at = i;
        let c = &found[i];
        calls.push(ActionCall::new("view.fit", serde_json::json!({ "points": [[c.bbox.min.lat(), c.bbox.min.lon()], [c.bbox.max.lat(), c.bbox.max.lon()]], "meters": 120 })));
        match c.feature {
            Some((layer, feature)) => calls.push(ActionCall::new("reference.select", serde_json::json!({ "layer": layer, "feature": feature }))),
            None => calls.push(crate::map::select(ds, &c.prims)),
        }
        if let Some((_, at)) = &mut t.gap_marks {
            *at = i;
        }
    }
}
