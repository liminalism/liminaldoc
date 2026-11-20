//! Markdown documents for the reader.
//!
//! A port of `MarkdownViewer.Wpf`'s `MarkdownDocumentService` onto the
//! reader's page model: [`model`] parses CommonMark into the same block and
//! inline set the WPF viewer converts from its Markdig AST, [`theme`] carries
//! its light/dark palettes and type scale verbatim, [`layout`] shapes and
//! paginates through cosmic-text, and [`engine`] serves the result behind the
//! standard [`DocumentEngine`](super::engine::DocumentEngine) boundary, so
//! search, selection, outlines, links, and tiling all work unchanged.
//!
//! Layout comes in two flows. Letter pages print like a document. Reflow
//! (the default) wraps the text to the window and cuts the column into
//! seamless strips, which is how the WPF viewer's `FlowDocument` read;
//! [`images`] decodes the document's local images for either.

pub mod engine;
pub mod images;
pub mod layout;
pub mod model;
pub mod theme;

pub use engine::{MarkdownEngine, MarkdownLine, MarkdownPage};
pub use layout::{MdFlow, MdInk, MdLink};
pub use model::{Block, Inline};
