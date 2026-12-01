//! Pure terminal and agent presentation calculations.
//!
//! Only value-in/value-out projection lives here: captured presentation
//! metadata becomes styled rows plus explicit geometry. Theme and configuration
//! discovery, exact-client flush, actor lineage acceptance and canonical screens
//! stay with the product.

pub mod base_frame;
pub mod diff_source;
pub mod log_frame;
pub mod markdown_theme;
pub mod mermaid;
pub mod style;
pub mod text_markdown;
pub mod text_measure;
