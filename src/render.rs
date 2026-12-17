//! CPU painting for Plain Music's single egui font atlas and solid controls.
//! Vertices and texture patches come from egui. No media bytes reach this code.
use std::sync::Arc;

use egui::{
    Color32, ColorImage, ImageData, TextureId, TexturesDelta,
    epaint::{ClippedPrimitive, Primitive, Vertex, WHITE_UV},
};

#[derive(Default)]
pub(super) struct Atlas(Option<Arc<ColorImage>>);

impl Atlas {
    pub(super) fn update(&mut self, mut changes: TexturesDelta) {
        if let Some(patches) = changes.set.remove(&TextureId::default()) {
            for patch in patches {
                let ImageData::Color(image) = patch.image;
                if let Some([x, y]) = patch.pos {
                    if let Some(atlas) = &mut self.0 {
                        let atlas = Arc::make_mut(atlas);
                        let stride = atlas.width();
                        for (i, row) in image.pixels().chunks_exact(image.width()).enumerate() {
                            let start = (y + i) * stride + x;
                            atlas.pixels_mut()[start..start + row.len()].copy_from_slice(row);
                        }
                    }
                } else {
                    self.0 = Some(image);
                }
            }
        }
        changes.clear();
    }

    pub(super) fn paint(
        &self,
        pixels: &mut [u32],
        width: usize,
        shapes: &[ClippedPrimitive],
        scale: f32,
    ) {
        let Some(atlas) = &self.0 else { return };
        let height = pixels.len() / width;
        for shape in shapes {
            let Primitive::Mesh(mesh) = &shape.primitive else {
                continue;
            };
            if mesh.texture_id != TextureId::default() {
                continue;
            }
            let clip = shape.clip_rect;
            let left = edge(clip.left() * scale).min(width);
            let right = edge(clip.right() * scale).min(width);
            let top = edge(clip.top() * scale).min(height);
            let bottom = edge(clip.bottom() * scale).min(height);
            for &[i, j, k] in mesh.indices.as_chunks::<3>().0 {
                let mut tri = [i, j, k].map(|n| {
                    let mut v = mesh.vertices[n as usize];
                    v.pos *= scale;
                    v
                });
                tri.sort_unstable_by(|a, b| a.pos.y.total_cmp(&b.pos.y));
                let [a, b, c] = tri;
                for y in edge(a.pos.y).max(top)..edge(c.pos.y).min(bottom) {
                    let center = y as f32 + 0.5;
                    let mut l = along(a, c, center);
                    let mut r = if center < b.pos.y {
                        along(a, b, center)
                    } else {
                        along(b, c, center)
                    };
                    if l.pos.x > r.pos.x {
                        std::mem::swap(&mut l, &mut r);
                    }
                    let start = edge(l.pos.x).max(left);
                    let end = edge(r.pos.x).min(right);
                    if start < end {
                        let row = &mut pixels[y * width + start..y * width + end];
                        span(row, start, l, r, atlas);
                    }
                }
            }
        }
    }
}

// Half-open spans assign a shared edge to exactly one triangle.
fn edge(value: f32) -> usize {
    (value - 0.5).ceil() as usize
}

fn along(a: Vertex, b: Vertex, y: f32) -> Vertex {
    let t = (y - a.pos.y) / (b.pos.y - a.pos.y);
    Vertex {
        pos: a.pos.lerp(b.pos, t),
        uv: a.uv.lerp(b.uv, t),
        color: if a.color == b.color {
            a.color
        } else {
            a.color.lerp_to_gamma(b.color, t)
        },
    }
}

fn rgb(c: Color32) -> u32 {
    u32::from_be_bytes([0, c.r(), c.g(), c.b()])
}

fn span(row: &mut [u32], start: usize, l: Vertex, r: Vertex, atlas: &ColorImage) {
    let solid = l.uv == WHITE_UV && r.uv == WHITE_UV;
    if solid && l.color == r.color && l.color.a() == 255 {
        row.fill(rgb(l.color));
        return;
    }
    let step = (r.pos.x - l.pos.x).recip();
    let x = start as f32 + 0.5 - l.pos.x;
    for (offset, pixel) in row.iter_mut().enumerate() {
        let t = (x + offset as f32) * step;
        let mut color = if l.color == r.color {
            l.color
        } else {
            l.color.lerp_to_gamma(r.color, t)
        };
        if !solid {
            let uv = l.uv.lerp(r.uv, t);
            let u = ((uv.x * atlas.width() as f32) as usize).min(atlas.width() - 1);
            let v = ((uv.y * atlas.height() as f32) as usize).min(atlas.height() - 1);
            color = color * atlas[(u, v)];
        }
        if color.a() != 0 {
            let [_, red, green, blue] = pixel.to_be_bytes();
            *pixel = rgb(Color32::from_rgb(red, green, blue).blend(color));
        }
    }
}
