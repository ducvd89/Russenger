use eframe::egui::{self, vec2, Color32, CornerRadius, Rect, Shape, Stroke, StrokeKind};

#[derive(Clone, Copy)]
pub enum Icon {
    Chat,
    Bag,
    Mail,
    Archive,
    Search,
    Lock,
    Muted,
    Video,
    Phone,
    Attachment,
    Emoji,
    Sticker,
    Send,
    Check,
    Checks,
    Pending,
}

pub fn paint(painter: &egui::Painter, icon: Icon, rect: Rect, color: Color32) {
    let scale = rect.width().min(rect.height()) / 24.0;
    let point = |x, y| rect.center() + vec2((x - 12.0) * scale, (y - 12.0) * scale);
    let bounds = |x1, y1, x2, y2| Rect::from_min_max(point(x1, y1), point(x2, y2));
    let stroke = Stroke::new((scale * 1.8).max(1.1), color);
    let line = |points: &[(f32, f32)]| {
        painter.add(Shape::line(points.iter().map(|&(x, y)| point(x, y)).collect(), stroke));
    };
    let closed_line = |points: &[(f32, f32)]| {
        painter.add(Shape::closed_line(points.iter().map(|&(x, y)| point(x, y)).collect(), stroke));
    };
    let box_outline = |x1, y1, x2, y2, rounding| {
        painter.rect_stroke(bounds(x1, y1, x2, y2), CornerRadius::same(rounding), stroke, StrokeKind::Middle);
    };
    match icon {
        Icon::Chat => closed_line(&[(3., 4.), (21., 4.), (21., 17.), (10., 17.), (5., 21.), (5., 17.), (3., 17.)]),
        Icon::Bag => {
            box_outline(4., 7., 20., 21., 2);
            line(&[(8., 8.), (8., 5.), (10., 3.), (14., 3.), (16., 5.), (16., 8.)]);
        }
        Icon::Mail => {
            box_outline(3., 5., 21., 19., 2);
            line(&[(3., 6.), (12., 13.), (21., 6.)]);
        }
        Icon::Archive => {
            box_outline(3., 4., 21., 9., 1);
            line(&[(5., 9.), (5., 20.), (19., 20.), (19., 9.)]);
            line(&[(10., 13.), (14., 13.)]);
        }
        Icon::Search => {
            painter.circle_stroke(point(10., 10.), 6. * scale, stroke);
            line(&[(14.5, 14.5), (20., 20.)]);
        }
        Icon::Lock => {
            box_outline(5., 10., 19., 21., 2);
            line(&[(8., 10.), (8., 6.), (10., 3.5), (14., 3.5), (16., 6.), (16., 10.)]);
        }
        Icon::Muted => {
            line(&[(7., 6.), (7., 12.), (4., 16.), (20., 16.), (17., 12.), (17., 7.), (15., 4.), (11., 4.)]);
            line(&[(10., 20.), (14., 20.)]);
            line(&[(3., 3.), (21., 21.)]);
        }
        Icon::Video => {
            box_outline(3., 6., 15., 18., 2);
            line(&[(15., 10.), (21., 6.5), (21., 17.5), (15., 14.)]);
        }
        Icon::Phone => closed_line(&[
            (5., 3.),
            (9., 7.),
            (7., 10.),
            (14., 17.),
            (17., 15.),
            (21., 19.),
            (18., 22.),
            (12., 20.),
            (5., 13.),
            (2., 7.),
        ]),
        Icon::Attachment => line(&[
            (7., 13.), (14., 6.), (15.5, 5.4), (17., 6.), (17.6, 7.5), (17., 9.),
            (10., 16.), (8.7, 16.5), (7.5, 16.), (7., 14.7), (7.5, 13.5),
            (15., 6.), (17.5, 5.), (20., 6.), (21., 8.5), (20., 11.),
            (11., 20.), (8., 21.), (5., 20.), (3.5, 17.5), (3.5, 15.), (5., 12.5), (14., 3.5),
        ]),
        Icon::Emoji => {
            painter.circle_stroke(point(12., 12.), 8.7 * scale, stroke);
            painter.circle_filled(point(8.7, 10.), 1.05 * scale, color);
            painter.circle_filled(point(15.3, 10.), 1.05 * scale, color);
            line(&[(8., 14.), (9., 15.5), (10.5, 16.5), (12., 16.9), (13.5, 16.5), (15., 15.5), (16., 14.)]);
        }
        Icon::Sticker => {
            line(&[(20.5, 13.), (20.5, 6.5), (19.5, 4.5), (17.5, 3.5), (6.5, 3.5),
                   (4.5, 4.5), (3.5, 6.5), (3.5, 17.5), (4.5, 19.5), (6.5, 20.5),
                   (13., 20.5), (20.5, 13.), (16., 13.), (14., 14.), (13., 16.), (13., 20.5)]);
            painter.circle_filled(point(9., 9.), 1.05 * scale, color);
            painter.circle_filled(point(15., 9.), 1.05 * scale, color);
            line(&[(8., 13.), (9.5, 14.2), (11., 14.7)]);
        }
        Icon::Send => {
            closed_line(&[(3., 4.), (21., 12.), (3., 20.), (7., 12.)]);
            line(&[(7., 12.), (16., 12.)]);
        }
        Icon::Check => line(&[(4., 12.), (9., 17.), (20., 6.)]),
        Icon::Checks => {
            line(&[(2., 12.), (7., 17.), (17., 7.)]);
            line(&[(11., 15.), (13., 17.), (23., 7.)]);
        }
        Icon::Pending => {
            painter.circle_stroke(point(12., 12.), 8. * scale, stroke);
            line(&[(12., 7.), (12., 12.), (15., 14.)]);
        }
    }
}

pub fn composer_button(
    ui: &mut egui::Ui,
    icon: Icon,
    active: bool,
    palette: &crate::theme::Palette,
    label: &str,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(38.0, 38.0), egui::Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
    let fill = if active { palette.row_selected } else if response.hovered() { palette.row_hover } else { palette.input };
    let color = if active || response.hovered() { palette.text } else { palette.secondary };
    ui.painter().rect_filled(rect, 10, fill);
    paint(ui.painter(), icon, Rect::from_center_size(rect.center(), vec2(22.0, 22.0)), color);
    response.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(label)
}

pub fn button(ui: &mut egui::Ui, icon: Icon, enabled: bool, size: f32, color: Color32, label: &str) -> egui::Response {
    ui.add_enabled_ui(enabled, |ui| {
        let (rect, response) = ui.allocate_exact_size(vec2(size + 10.0, size + 8.0), egui::Sense::click());
        let icon_rect = Rect::from_center_size(rect.center(), vec2(size, size));
        let tint = if response.hovered() { ui.visuals().strong_text_color() } else { color };
        paint(ui.painter(), icon, icon_rect, if enabled { tint } else { tint.gamma_multiply(0.45) });
        response.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(label)
    })
    .inner
}
