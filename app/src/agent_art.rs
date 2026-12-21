//! How the assistant (see [`crate::agent`]) sees and edits pictures: renderings of the slide and of
//! catalog illustrations, the colour layers of an SVG, and its markup.

use crate::agent::Step;
use crate::ai::AiImage;
use crate::app::BioCartoon;
use crate::assets::{ImgState, Request};
use crate::catalog::AssetRow;
use crate::control::{check_args, color, item_json};
use crate::doc::{ImageSource, Item, ItemKind, LayerStyle, Slide, TextAlign};
use crate::export::{Cached, Vector};
use crate::panels::{named_layers, offered_layers, same_colors};
use egui::{Pos2, Rect, Vec2};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

/// Longest side, in pixels, of a picture the model is shown.
const SHOT_SIDE: u32 = 1024;
/// Most illustrations in one look, and the side of each one's cell.
const SHEET_MAX: usize = 9;
const SHEET_CELL: f32 = 320.0;
/// Longest markup read_svg returns, in kilobytes.
const SVG_KB: u64 = 60;
const SVG_MAX_KB: u64 = 200;

/// A picture to render for the model, off the UI thread.
pub(crate) struct Shot {
    slide: Slide,
    page: Rect,
    background: [u8; 4],
    requests: HashMap<String, Request>,
    cached: HashMap<String, Cached>,
}

impl Shot {
    /// The rendering as a base64 PNG.
    pub fn png(self, ctx: &egui::Context) -> Result<String, String> {
        use base64::Engine;
        let img = crate::export::thumbnail(ctx, &self.slide, self.page, self.background, &self.requests, &self.cached, SHOT_SIDE)?;
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).map_err(|e| e.to_string())?;
        Ok(base64::engine::general_purpose::STANDARD.encode(png))
    }
}

/// A picture's colour layers as [`BioCartoon::image_layers`] offers them, by name.
type Layers = Vec<(String, Vec<[u8; 3]>)>;

/// Restyle the layers that `changes` names, leaving `styles` holding only what differs from the
/// drawing.
fn restyle(styles: &mut Vec<LayerStyle>, offered: &Layers, changes: &[Value]) -> Result<(), String> {
    for c in changes {
        let name = c["name"].as_str().ok_or("each layer needs its name")?;
        let (_, colors) = offered.iter().find(|(n, _)| n.eq_ignore_ascii_case(name.trim())).ok_or_else(|| {
            format!("no layer {name:?}; this picture has {}", offered.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", "))
        })?;
        let mut style = match styles.iter().position(|l| same_colors(&l.colors, colors)) {
            Some(i) => styles.remove(i),
            None => LayerStyle { colors: colors.clone(), color: None, opacity: 1.0 },
        };
        match &c["color"] {
            Value::Null => {}
            Value::Array(a) if a.is_empty() => style.color = None,
            Value::Array(a) if a.len() >= 3 => style.color = color(c, "color").map(|c| [c[0], c[1], c[2]]),
            _ => return Err(format!("{name}: color must be [r, g, b]")),
        }
        if let Some(o) = c["opacity"].as_f64() {
            style.opacity = o.clamp(0.0, 1.0) as f32;
        }
        if !style.is_plain() {
            styles.push(style);
        }
    }
    Ok(())
}

/// `svg` with each of `edits` made; an error if one doesn't apply.
fn apply_edits(svg: &str, edits: &[Value]) -> Result<String, String> {
    let mut out = svg.to_string();
    for (i, e) in edits.iter().enumerate() {
        let n = i + 1;
        let find = e["find"].as_str().filter(|f| !f.is_empty()).ok_or_else(|| format!("edit {n}: find required"))?;
        let with = e["replace"].as_str().ok_or_else(|| format!("edit {n}: replace required"))?;
        match out.matches(find).count() {
            0 => return Err(format!("edit {n}: its text isn't in the markup; copy it exactly from read_svg")),
            k if k > 1 && e["all"].as_bool() != Some(true) => return Err(format!("edit {n}: its text occurs {k} times; give more of it, or set all")),
            _ => out = out.replace(find, with),
        }
    }
    Ok(out)
}

/// Keep a picture where it was on the page after its drawing's box changed from `old` to `new` (in
/// its own units), as when a part was added at its side. A cropped one keeps its rect and shows
/// the same part of the drawing.
fn refit(it: &mut Item, old: Rect, new: Rect) {
    let (rect, rotation, flip_h, flip_v) = (it.rect(), it.rotation, it.flip_h, it.flip_v);
    let ItemKind::Image { crop, .. } = &mut it.kind else { return };
    if *crop != [0.0, 0.0, 1.0, 1.0] {
        let x = |u: f32| ((old.min.x + u * old.width() - new.min.x) / new.width()).clamp(0.0, 1.0);
        let y = |v: f32| ((old.min.y + v * old.height() - new.min.y) / new.height()).clamp(0.0, 1.0);
        *crop = [x(crop[0]), y(crop[1]), x(crop[2]), y(crop[3])];
        return;
    }
    let k = rect.size() / old.size();
    let mut d = (new.center() - old.center()) * k;
    if flip_h { d.x = -d.x; }
    if flip_v { d.y = -d.y; }
    let center = rect.center() + egui::emath::Rot2::from_angle(rotation) * d;
    it.set_rect(Rect::from_center_size(center, new.size() * k));
}

/// Parse markup the model wrote and render it, for saving.
fn drawn(svg: String) -> Result<(AiImage, Rect), String> {
    let v = Vector::parse(svg.as_bytes())?;
    let image = v.render(crate::assets::MAX_SIDE)?;
    if image.pixels().all(|p| p.0[3] == 0) {
        return Err("svg: nothing in it is visible".into());
    }
    Ok((AiImage { image, svg: Some(svg) }, v.content()))
}

impl BioCartoon {
    /// Run a tool that works on pictures.
    pub(crate) fn agent_art(&mut self, name: &str, args: &Value, ctx: &egui::Context) -> Step {
        // An item just placed takes its picture's proportions first if that is loaded already.
        self.fit_images();
        self.try_agent_art(name, args, ctx).unwrap_or_else(|e| Step::Done(Err(e)))
    }

    fn try_agent_art(&mut self, name: &str, args: &Value, ctx: &egui::Context) -> Result<Step, String> {
        let list = |k: &str| args[k].as_array().map(Vec::as_slice).unwrap_or_default();
        match name {
            "look_at_assets" => {
                let rows: Vec<AssetRow> = list("ids").iter().filter_map(|id| self.agent.assets.get(id.as_str()?)).cloned().collect();
                if rows.is_empty() || rows.len() > SHEET_MAX {
                    return Err(format!("give 1 to {SHEET_MAX} asset ids"));
                }
                return self.look_at_assets(&rows, ctx);
            }
            "look_at_slide" => {
                let ids: Vec<u64> = list("ids").iter().filter_map(Value::as_u64).collect();
                return self.look_at_slide(&ids, ctx);
            }
            "insert_svg" => return self.insert_svg(args, ctx).map(|v| Step::Done(Ok(v))),
            _ => {}
        }

        // The rest are about one picture on the slide.
        let id = args["item"].as_u64().ok_or("item required")?;
        let (source, styles, title) = {
            let it = self.require_item(id)?;
            let ItemKind::Image { source, layers, .. } = &it.kind else { return Err(format!("item {id} is not a picture")) };
            (source.clone(), layers.clone(), it.name.clone())
        };
        let layered = matches!(name, "read_layers" | "color_layers");
        if let (true, ImageSource::Asset { id, .. }) = (layered, &source) {
            // Its row names the layers.
            if let Some(req) = self.agent_lookup(std::slice::from_ref(id)) {
                return Ok(Step::Catalog(req));
            }
        }
        match self.agent_load(&[source.clone()], ctx) {
            None => return Ok(Step::Loading),
            Some(failed) if !failed.is_empty() => return Err(format!("the picture of {title} didn't load")),
            Some(_) => {}
        }
        let vector = self.images.vector(&source.cache_key()).ok_or("this picture has no SVG, so it has no layers or shapes to edit; update_item's overlay, saturation and crop work on it, or swap in one with an SVG (search_catalog's vector_only)")?;
        if layered {
            let named = match &source {
                ImageSource::Asset { id, .. } => self.agent.assets.get(id).map(|r| named_layers(&r.layers)).unwrap_or_default(),
                _ => Vec::new(),
            };
            let offered = offered_layers(named, vector.colors());
            let mut styles = styles;
            if name == "color_layers" {
                let before = styles.clone();
                if args["reset"].as_bool() == Some(true) {
                    styles.clear();
                }
                restyle(&mut styles, &offered, list("layers"))?;
                if styles != before {
                    self.commit();
                    if let Some(ItemKind::Image { layers, .. }) = self.item_mut(id).map(|it| &mut it.kind) {
                        *layers = styles.clone();
                    }
                }
            }
            let layers: Vec<Value> = offered
                .iter()
                .map(|(name, colors)| {
                    let mut v = json!({"name": name, "drawn_in": colors});
                    if let Some(l) = styles.iter().find(|l| same_colors(&l.colors, colors)) {
                        v["color"] = json!(l.color);
                        v["opacity"] = json!(l.opacity);
                    }
                    v
                })
                .collect();
            return Ok(Step::Done(Ok(json!({"id": id, "name": title, "layers": layers}))));
        }

        // The drawing as it looks now, its restyled layers included (as for the other AI edits).
        let shown = vector.restyled(&styles).map_or(vector, Arc::new);
        let svg = shown.to_short_svg();
        if name == "read_svg" {
            let max = args["max_kb"].as_u64().unwrap_or(SVG_KB).clamp(1, SVG_MAX_KB);
            if svg.len() as u64 > max * 1024 {
                return Err(format!("the markup is {} KB, over {max} KB: too detailed to edit as code. Recolor or hide its layers instead, or find a simpler illustration", svg.len() / 1024 + 1));
            }
            return Ok(Step::Done(Ok(json!({"id": id, "name": title, "svg": svg}))));
        }
        let edits = list("edits");
        if edits.is_empty() {
            return Err("edits required".into());
        }
        let (made, content) = drawn(apply_edits(&svg, edits)?)?;
        let path = self.save_ai_image(ctx, &Self::drawing_stem(id), made)?;
        self.commit();
        let it = self.item_mut(id).ok_or("item vanished")?;
        refit(it, shown.content(), content);
        it.fitted = true;
        if let ItemKind::Image { source, layers, .. } = &mut it.kind {
            // The edit still owes the original's credit, and has the restyled colours itself.
            *source = source.derived(path);
            layers.clear();
        }
        Ok(Step::Done(Ok(item_json(self.require_item(id)?))))
    }

    /// The file name of an edited copy of item `id`'s picture.
    fn drawing_stem(id: u64) -> String {
        format!("{id}-{}", chrono::Utc::now().format("%Y%m%d%H%M%S%3f"))
    }

    /// Ask for the pictures of `sources`: `None` while some are loading, then the titles of those
    /// that didn't load. Called each frame until then, as loads nobody asks for are dropped.
    fn agent_load(&mut self, sources: &[ImageSource], ctx: &egui::Context) -> Option<Vec<String>> {
        let (mut loading, mut failed) = (Vec::new(), Vec::new());
        for s in sources {
            let (state, title) = match s {
                ImageSource::Asset { key, svg, title, .. } => (self.images.asset_image(key, svg.as_deref(), None), title.clone()),
                ImageSource::File { path, .. } => (self.images.file(path), "a picture file".to_string()),
            };
            match state {
                ImgState::Loading => loading.push(title),
                ImgState::Failed(_) => failed.push(title),
                ImgState::Ready { .. } => {}
            }
        }
        if !loading.is_empty() && !self.agent_waited(ctx) {
            return None;
        }
        failed.extend(loading);
        Some(failed)
    }

    /// `slide` to render once its pictures are here; `about` says what it shows.
    fn agent_shot(&mut self, slide: Slide, page: Rect, background: [u8; 4], mut about: Value, ctx: &egui::Context) -> Step {
        let sources: Vec<ImageSource> = slide.items.iter().filter_map(|it| if let ItemKind::Image { source, .. } = &it.kind { Some(source.clone()) } else { None }).collect();
        let Some(failed) = self.agent_load(&sources, ctx) else { return Step::Loading };
        if !failed.is_empty() {
            about["missing"] = json!(format!("didn't load, so not shown: {}", failed.join(", ")));
        }
        let (mut requests, cached) = self.render_inputs(&slide);
        // What didn't load isn't tried again.
        requests.retain(|k, _| cached.contains_key(k));
        Step::Shot(Shot { slide, page, background, requests, cached }, about)
    }

    fn look_at_slide(&mut self, ids: &[u64], ctx: &egui::Context) -> Result<Step, String> {
        for id in ids {
            self.require_item(*id)?;
        }
        let mut slide = self.slide().clone();
        let background = self.doc.background_of(&slide);
        let mut page = self.doc.page_rect();
        if !ids.is_empty() {
            slide.items.retain(|it| ids.contains(&it.id));
            let r = slide.items.iter().map(crate::export::item_bounds).reduce(|a, b| a.union(b)).unwrap_or(page);
            page = r.expand(r.size().max_elem().max(8.0) * 0.04);
        }
        let about = json!({"shows": {"x": page.min.x, "y": page.min.y, "width": page.width(), "height": page.height()}});
        Ok(self.agent_shot(slide, page, background, about, ctx))
    }

    /// The illustrations in a grid, each over its id.
    fn look_at_assets(&mut self, rows: &[AssetRow], ctx: &egui::Context) -> Result<Step, String> {
        let cols = rows.len().min(3);
        let label = 28.0;
        let mut items = Vec::new();
        for (i, r) in rows.iter().enumerate() {
            let cell = Pos2::new((i % cols) as f32 * SHEET_CELL, (i / cols) as f32 * (SHEET_CELL + label));
            let source = Self::asset_source(r);
            // Its loaded picture's proportions, which the catalog's PNG may not share.
            let key = source.cache_key();
            let size = match (self.images.vector(&key), self.images.get(&key)) {
                (Some(v), _) => v.size(),
                (None, Some(ImgState::Ready { size, .. })) => Vec2::new(size[0] as f32, size[1] as f32),
                _ => Vec2::new(r.png_width.max(1) as f32, r.png_height.max(1) as f32),
            };
            let size = size * ((SHEET_CELL - 24.0) / size.max_elem().max(1.0));
            let kind = ItemKind::Image { source, crop: [0.0, 0.0, 1.0, 1.0], overlay: [255, 255, 255, 0], layers: Vec::new(), saturation: 1.0 };
            let mut picture = Item::new(2 * i as u64 + 1, r.title.clone(), kind, cell + (Vec2::splat(SHEET_CELL) - size) / 2.0, size);
            picture.fitted = true;
            let text = ItemKind::text(r.id.clone(), 16.0, [30, 30, 30, 255], TextAlign::Center, false);
            items.push(picture);
            items.push(Item::new(2 * i as u64 + 2, "Id", text, cell + Vec2::new(0.0, SHEET_CELL), Vec2::new(SHEET_CELL, label)));
        }
        let page = Rect::from_min_size(Pos2::ZERO, Vec2::new(cols as f32 * SHEET_CELL, rows.len().div_ceil(cols) as f32 * (SHEET_CELL + label)));
        let about = json!({"shown": rows.iter().map(|r| json!({"id": r.id, "title": r.title, "variant": r.variant})).collect::<Vec<_>>()});
        let slide = Slide { items, ..Default::default() };
        Ok(self.agent_shot(slide, page, [255; 4], about, ctx))
    }

    /// Swap an item's picture for `row`, as picking one of its style presets does.
    pub(crate) fn agent_replace_asset(&mut self, row: &AssetRow, args: &Value) -> Result<Value, String> {
        let id = args["item"].as_u64().ok_or("item required")?;
        if !matches!(self.require_item(id)?.kind, ItemKind::Image { .. }) {
            return Err(format!("item {id} is not a picture"));
        }
        self.replace_target = Some(id);
        self.insert_asset(row);
        self.fit_images();
        Ok(item_json(self.require_item(id)?))
    }

    /// Put a picture the model drew on the slide, or in an item's place.
    fn insert_svg(&mut self, args: &Value, ctx: &egui::Context) -> Result<Value, String> {
        let svg = args["svg"].as_str().ok_or("svg required")?.trim().to_string();
        let name = args["name"].as_str().map(str::trim).filter(|n| !n.is_empty()).ok_or("name required")?;
        let mut place = args.clone();
        if let Some(o) = place.as_object_mut() {
            o.remove("svg");
            o.remove("replace_item");
        }
        check_args("update_item", &place)?;
        let target = args["replace_item"].as_u64();
        if let Some(id) = target {
            if !matches!(self.require_item(id)?.kind, ItemKind::Image { .. }) {
                return Err(format!("item {id} is not a picture"));
            }
        }
        let (made, content) = drawn(svg)?;
        let Some(id) = target else {
            // Kept with the other generated pictures, so it can be used again.
            let path = self.keep_generated(ctx, made, name).ok_or("the drawing couldn't be saved")?;
            self.insert_file(std::path::Path::new(&path));
            return self.place_inserted(&place);
        };
        let path = self.save_ai_image(ctx, &Self::drawing_stem(id), made)?;
        self.commit();
        let it = self.item_mut(id).ok_or("item vanished")?;
        // As large as the picture it takes the place of, around the same centre.
        let (center, area) = (it.rect().center(), it.size[0] * it.size[1]);
        let w = (area * content.width() / content.height()).sqrt();
        it.set_rect(Rect::from_center_size(center, Vec2::new(w, w * content.height() / content.width())));
        it.fitted = true;
        if let ItemKind::Image { source, crop, overlay, layers, saturation } = &mut it.kind {
            // Redrawn from the picture there, so it still owes that one's credit.
            *source = source.derived(path);
            *crop = [0.0, 0.0, 1.0, 1.0];
            *overlay = [255, 255, 255, 0];
            *saturation = 1.0;
            layers.clear();
        }
        self.commit_patch(id, &place)?;
        Ok(item_json(self.require_item(id)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layers_restyle_by_name() {
        let offered: Layers = vec![("Glass".into(), vec![[1, 1, 1]]), ("Liquid".into(), vec![[2, 2, 2], [3, 3, 3]])];
        let mut styles = vec![LayerStyle { colors: vec![[1, 1, 1]], color: None, opacity: 0.5 }];
        restyle(&mut styles, &offered, &[json!({"name": "liquid", "color": [0, 0, 255]})]).unwrap();
        assert_eq!(styles.len(), 2);
        assert_eq!((styles[1].colors.len(), styles[1].color), (2, Some([0, 0, 255])));
        // Back to its own colours and fully opaque: nothing left to keep.
        restyle(&mut styles, &offered, &[json!({"name": "Liquid", "color": []}), json!({"name": "Glass", "opacity": 1})]).unwrap();
        assert!(styles.is_empty());
        assert!(restyle(&mut styles, &offered, &[json!({"name": "Lid", "opacity": 0})]).unwrap_err().contains("Glass, Liquid"));
        assert!(restyle(&mut styles, &offered, &[json!({"name": "Glass", "color": "red"})]).is_err());
    }

    #[test]
    fn edits_apply_once_or_not_at_all() {
        let svg = "<g><a/><b/><a/></g>";
        assert_eq!(apply_edits(svg, &[json!({"find": "<b/>", "replace": "<c/>"}), json!({"find": "<c/>", "replace": ""})]).unwrap(), "<g><a/><a/></g>");
        assert!(apply_edits(svg, &[json!({"find": "<a/>", "replace": ""})]).unwrap_err().contains("2 times"));
        assert_eq!(apply_edits(svg, &[json!({"find": "<a/>", "replace": "", "all": true})]).unwrap(), "<g><b/></g>");
        assert!(apply_edits(svg, &[json!({"find": "<x/>", "replace": ""})]).is_err());
    }

    /// A part added at a drawing's side makes the item grow to that side, at the same scale.
    #[test]
    fn an_edited_picture_stays_put() {
        let item = |crop| {
            let kind = ItemKind::Image { source: ImageSource::file("a.svg".into()), crop, overlay: [0; 4], layers: Vec::new(), saturation: 1.0 };
            Item::new(1, "A", kind, Pos2::new(100.0, 100.0), Vec2::new(200.0, 100.0))
        };
        let old = Rect::from_min_size(Pos2::ZERO, Vec2::new(20.0, 10.0));
        let new = Rect::from_min_size(Pos2::ZERO, Vec2::new(30.0, 10.0));
        let mut it = item([0.0, 0.0, 1.0, 1.0]);
        refit(&mut it, old, new);
        assert_eq!(it.rect(), Rect::from_min_size(Pos2::new(100.0, 100.0), Vec2::new(300.0, 100.0)));
        // Mirrored, it grows to the other side.
        let mut it = item([0.0, 0.0, 1.0, 1.0]);
        it.flip_h = true;
        refit(&mut it, old, new);
        assert_eq!(it.rect(), Rect::from_min_size(Pos2::new(0.0, 100.0), Vec2::new(300.0, 100.0)));
        let mut it = item([0.0, 0.0, 0.75, 1.0]);
        refit(&mut it, old, new);
        let ItemKind::Image { crop, .. } = &it.kind else { unreachable!() };
        assert_eq!((it.rect().width(), crop[2]), (200.0, 0.5));
    }

    /// The markup the model reads draws the same picture, and finds its text again.
    #[test]
    fn short_markup_draws_the_same() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 50"><path d="M10.123456 10.98765L90.3333333 10L50 40.77777z" fill="#ff0000"/></svg>"##;
        let v = Vector::parse(svg.as_bytes()).unwrap();
        let short = v.to_short_svg();
        assert_eq!(short, v.to_short_svg());
        let (made, content) = drawn(short).unwrap();
        assert!((content.width() - v.content().width()).abs() < 0.3);
        assert_eq!(made.image.dimensions().0, crate::assets::MAX_SIDE);
        assert!(drawn("<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 9 9\"/>".into()).is_err());
    }
}
