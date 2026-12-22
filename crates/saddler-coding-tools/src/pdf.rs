//! PDF pages for Read: each page's text, and the page as a PNG.

use std::ops::Range;

use hayro::hayro_interpret::font::{Glyph, GlyphRun};
use hayro::hayro_interpret::hayro_cmap::BfString;
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, SoftMask, TransformExt as _, interpret_page,
};
use hayro::hayro_syntax::page::Page;
use hayro::hayro_syntax::{LoadPdfError, Pdf};
use hayro::kurbo::{BezPath, Rect, Shape as _};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings};
use saddler_core::ToolOutcome;

use crate::MAX_TEXT_BYTES;
use crate::files::{MAX_IMAGE_BYTES, image};

/// Model APIs scale larger images down.
const MAX_EDGE_PX: f32 = 1568.0;
const MAX_PIXELS: f32 = 1_200_000.0;
const MAX_PAGES: usize = 20;
const MAX_PAGES_UNASKED: usize = 10;

/// The pages `spec` names (empty: all of a short PDF).
pub(crate) fn pages(data: Vec<u8>, spec: &str) -> Result<ToolOutcome, String> {
    let pdf = Pdf::new(data).map_err(|e| match e {
        LoadPdfError::Decryption(_) => "the PDF is encrypted",
        LoadPdfError::Invalid => "the PDF is not readable",
    })?;
    let all = pdf.pages();
    let range = page_range(spec, all.len())?;
    let mut out = ToolOutcome {
        text: format!(
            "Pages {}-{} of {}, each also as an image.\n",
            range.start + 1,
            range.end,
            all.len()
        ),
        ..Default::default()
    };
    let cache = RenderCache::new();
    for i in range {
        let page = &all[i];
        let text = page_text(page);
        if text.is_empty() {
            out.text
                .push_str(&format!("\nPage {} has no text.\n", i + 1));
        } else {
            out.text.push_str(&format!("\nPage {}:\n{text}\n", i + 1));
        }
        let (w, h) = page.render_dimensions();
        let scale = (MAX_EDGE_PX / w.max(h)).min((MAX_PIXELS / (w * h)).sqrt());
        let png = hayro::render(
            page,
            &cache,
            &InterpreterSettings::default(),
            &RenderSettings::default(),
            &PixmapSettings {
                x_scale: scale,
                y_scale: scale,
                bg_color: WHITE,
            },
        )
        .into_png()
        .map_err(|e| format!("page {}: {e}", i + 1))?;
        if png.len() > MAX_IMAGE_BYTES {
            return Err(format!(
                "page {} is {} bytes as an image; Read shows images up to {MAX_IMAGE_BYTES}",
                i + 1,
                png.len()
            ));
        }
        out.images.push(image("image/png", &png));
    }
    if out.text.len() > MAX_TEXT_BYTES {
        out.text
            .truncate(out.text.floor_char_boundary(MAX_TEXT_BYTES));
        out.text
            .push_str("\n<text cut here: ask for fewer pages>\n");
    }
    Ok(out)
}

/// The 0-based pages `spec` ("3" or "1-5") names in a PDF of `n`.
fn page_range(spec: &str, n: usize) -> Result<Range<usize>, String> {
    if n == 0 {
        return Err("the PDF has no pages".into());
    }
    let spec = spec.trim();
    if spec.is_empty() {
        if n > MAX_PAGES_UNASKED {
            return Err(format!(
                "the PDF has {n} pages: pass pages (\"1-5\", at most {MAX_PAGES}) to read it"
            ));
        }
        return Ok(0..n);
    }
    let (first, last) = spec.split_once('-').unwrap_or((spec, spec));
    let range = first.trim().parse().ok().zip(last.trim().parse().ok());
    let Some((first, last)) = range.filter(|(a, b): &(usize, usize)| *a > 0 && a <= b) else {
        return Err(format!(
            "pages \"{spec}\" is not a page or a range like \"1-5\""
        ));
    };
    if last - first >= MAX_PAGES {
        return Err(format!("Read shows at most {MAX_PAGES} pages at a time"));
    }
    if first > n {
        return Err(format!(
            "page {first} is past the end: the PDF has {n} pages"
        ));
    }
    Ok(first - 1..last.min(n))
}

/// A page's text line by line; empty when it has none, like a scan.
fn page_text(page: &Page<'_>) -> String {
    let (w, h) = page.render_dimensions();
    let mut ctx = Context::new(
        page.initial_transform(true).to_kurbo(),
        Rect::new(0.0, 0.0, w.into(), h.into()),
        &InterpreterCache::new(),
        page.xref(),
        InterpreterSettings::default(),
    );
    let mut glyphs = Glyphs(Vec::new());
    interpret_page(page, &mut ctx, &mut glyphs);
    let mut out = String::new();
    let mut prev: Option<Rect> = None;
    for (text, r) in glyphs.0 {
        if text.trim().is_empty() {
            if !out.is_empty() && !out.ends_with(char::is_whitespace) {
                out.push(' ');
            }
            continue;
        }
        if let Some(p) = prev {
            let line = r.height().max(p.height()).max(1.0);
            if (r.center().y - p.center().y).abs() > line * 0.6 {
                out.truncate(out.trim_end().len());
                out.push('\n');
            } else if r.x0 - p.x1 > line * 0.3 && !out.ends_with(char::is_whitespace) {
                out.push(' ');
            }
        }
        out.push_str(&text);
        prev = Some(r);
    }
    out.trim().to_owned()
}

/// Each glyph's text and its box on the page, in drawing order.
struct Glyphs(Vec<(String, Rect)>);

impl<'a> Device<'a> for Glyphs {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}

    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        for glyph in run.glyphs() {
            let text = match glyph.as_unicode() {
                Some(BfString::Char(c)) => c.to_string(),
                Some(BfString::String(s)) => s,
                None => continue,
            };
            let at = props.transform * glyph.transform();
            let rect = match &**glyph {
                Glyph::Outline(o) => at.transform_rect_bbox(o.outline().bounding_box()),
                Glyph::Type3(_) => Rect::from_origin_size(at.translation().to_point(), (0.0, 0.0)),
            };
            self.0.push((text, rect));
        }
    }
}
