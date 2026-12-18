use super::*;

pub(super) struct VideoFrameElement {
    pub(super) frame: VisibleFrame,
    pub(super) source_size: RenderSize,
}

impl gpui::Element for VideoFrameElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&gpui::GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> (gpui::LayoutId, Self::RequestLayoutState) {
        let style = gpui::Style {
            size: gpui::Size {
                width: gpui::Length::Definite(gpui::DefiniteLength::Fraction(1.0)),
                height: gpui::Length::Definite(gpui::DefiniteLength::Fraction(1.0)),
            },
            ..Default::default()
        };

        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&gpui::GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut gpui::App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&gpui::GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        _cx: &mut gpui::App,
    ) {
        let Some(fitted_bounds) = aspect_fit_bounds(bounds, self.source_size) else {
            return;
        };

        // The adaptive viewport already keeps the fitted image inside the
        // window's corners. No rounded image mask or cropping is needed.
        match &self.frame {
            #[cfg(target_os = "macos")]
            VisibleFrame::Surface { buffer, color, .. } => {
                window.paint_video_surface(fitted_bounds, buffer.clone(), Some(color.clone()))
            }
            VisibleFrame::Image(image) => {
                _ = window.paint_image(
                    bounds,
                    fitted_bounds,
                    gpui::Corners::default(),
                    image.clone(),
                    0,
                    false,
                );
            }
        }
    }
}
