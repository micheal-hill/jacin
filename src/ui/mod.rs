//! UI components for the IME
//!
//! Contains the unified popup window and text rendering functionality.

mod layout;
mod overlay;
mod text_render;
mod theme;
mod toolbar;
mod unified_window;

pub use layout::{Header, PopupContent};
pub(crate) use layout::{MAX_GRID_ROWS, popupmenu_float};
pub use overlay::Overlay;
pub use text_render::TextRenderer;
pub use theme::Theme;
pub use toolbar::{Toolbar, draw_block, draw_toolbar, toolbar_height, toolbar_place};
pub use unified_window::UnifiedPopup;
