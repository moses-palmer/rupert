use std::{
    cell::RefCell,
    collections::HashSet,
    ops::Deref,
    sync::{
        Arc, Mutex, Weak,
        mpsc::{self, Receiver},
    },
    thread,
};

use comrak::{
    arena_tree::Node,
    nodes::{Ast, ListDelimType, ListType, NodeValue},
};

use image::{GenericImageView, ImageReader, Rgba};

use syntect::{
    easy::HighlightLines,
    highlighting::{Color as SyntectColor, FontStyle, Theme, ThemeSet},
    parsing::SyntaxSet,
    util::LinesWithEndings,
};

use ratatui::{
    layout::Size,
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
};

use crate::presentation::Page;

#[derive(Clone, Debug)]
pub enum Error {
    /// The context could not be generated.
    Context {
        /// The error message.
        message: String,
    },

    /// An unsupported element was encountered.
    UnsupportedElement {
        /// The unsupported element.
        node: NodeValue,

        /// The line number of the unsupported element.
        line: u32,
    },

    /// An invalid image was encountered.
    InvalidImage {
        /// The error message.
        message: String,

        /// The image source.
        source: String,

        /// The line number of the unsupported element.
        line: u32,
    },
}

impl ::std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Context { message } => {
                write!(f, "failed to generate context: {message}")
            }
            Error::UnsupportedElement { node, line } => {
                write!(f, "unsupported element {node:?} on line {line}")
            }
            Error::InvalidImage {
                message,
                source,
                line,
            } => {
                write!(f, "invalid image '{source}' on line {line}: {message}")
            }
        }
    }
}

/// The context used during transform.
pub struct Context<'a> {
    /// The footnotes on the current page.
    pub footnotes: Footnotes<'a>,

    /// The known language syntaxes.
    pub syntax_set: SyntaxSet,

    /// The known language syntax highlighting themes.
    pub theme: Theme,

    /// The context used for images.
    pub image: ImageContext,
}

impl<'a> Context<'a> {
    /// Constructs an empty context.
    pub fn empty() -> Result<Self, Error> {
        let theme = ThemeSet::load_defaults()
            .themes
            .remove("base16-ocean.dark")
            .ok_or_else(|| Error::Context {
                message: format!("failed to load theme"),
            })?;
        let background_color = theme.settings.background.as_ref().map(image_color);
        Ok(Context {
            footnotes: Default::default(),
            syntax_set: SyntaxSet::load_defaults_newlines(),
            theme,
            image: ImageContext::try_new(background_color)?,
        })
    }
}

/// The context used for images.
pub struct ImageContext {
    /// The image picker used to render images.
    pub picker: ratatui_image::picker::Picker,

    /// Resize requests waiting for a background worker.
    workers: Mutex<
        Vec<(
            Receiver<ratatui_image::thread::ResizeRequest>,
            Weak<Mutex<ratatui_image::thread::ThreadProtocol>>,
        )>,
    >,
}

impl ImageContext {
    /// Creates a new image context.
    pub fn try_new(background_color: Option<Rgba<u8>>) -> Result<Self, Error> {
        let mut picker =
            ratatui_image::picker::Picker::from_query_stdio().map_err(|e| Error::Context {
                message: format!("failed to load image picker: {e}"),
            })?;
        picker.set_background_color(background_color);
        Ok(ImageContext {
            picker,
            workers: Mutex::new(Vec::new()),
        })
    }

    /// Creates a new image data from a dynamic image.
    ///
    /// # Arguments
    /// *  `image` - The dynamic image.
    pub fn image(&self, image: image::DynamicImage) -> Result<ImageData, Error> {
        let size = image.dimensions();
        let height = (size.1 as f32 / self.picker.font_size().height as f32).ceil() as u16;

        let (sender, receiver) = mpsc::channel();
        let protocol = Arc::new(Mutex::new(ratatui_image::thread::ThreadProtocol::new(
            sender,
            Some(self.picker.new_resize_protocol(image)),
        )));

        self.workers
            .lock()
            .unwrap()
            .push((receiver, Arc::downgrade(&protocol)));
        self.resize_in_background();

        Ok(ImageData {
            size,
            height,
            protocol,
            previous_size: Arc::new(Mutex::new(Size::default())),
        })
    }

    /// Starts a background thread to resize images.
    pub fn resize_in_background(&self) {
        for (receiver, protocol) in self.workers.lock().unwrap().drain(..) {
            thread::spawn(move || {
                while let Ok(request) = receiver.recv() {
                    match request.resize_encode() {
                        Ok(response) => {
                            let Some(protocol) = protocol.upgrade() else {
                                break;
                            };
                            protocol.lock().unwrap().update_resized_protocol(response);
                        }
                        _ => break,
                    }
                }
            });
        }
    }
}

/// A collection of sections.
#[derive(Clone, Debug)]
pub struct Sections<'a> {
    /// The sections.
    sections: Vec<Section<'a>>,

    /// The margin between sections.
    pub inner_margin: u16,
}

impl<'a> Sections<'a> {
    /// Constructs sections from a page.
    ///
    /// # Arguments
    /// *  `context` - The context used during transform.
    /// *  `page` - The source page.
    pub fn from_page(context: &mut Context<'a>, page: &'a Page<'a>) -> Result<Self, Error> {
        let mut sections = Vec::new();
        for source in page.nodes() {
            section(context, source, &mut sections, Style::default())?;
        }
        Ok(sections.into())
    }

    /// Reorders all ordered list items in a list of sections.
    ///
    /// # Arguments
    /// *  `start_at` - The starting index.
    fn list_item_reorder(&mut self, start_at: usize) {
        self.sections
            .iter_mut()
            .filter(|section| matches!(section, Section::ListItemOrdered { .. }))
            .enumerate()
            .for_each(|(i, mut section)| {
                if let Section::ListItemOrdered { ordinal, .. } = &mut section {
                    *ordinal = start_at + i
                }
            });
    }
}

impl<'a> Deref for Sections<'a> {
    type Target = [Section<'a>];

    fn deref(&self) -> &Self::Target {
        &self.sections
    }
}

impl<'a> From<Vec<Section<'a>>> for Sections<'a> {
    fn from(source: Vec<Section<'a>>) -> Self {
        {
            Self {
                sections: source,
                inner_margin: 1,
            }
        }
    }
}

/// A page section.
#[derive(Clone, Debug)]
pub enum Section<'a> {
    /// A block quote.
    BlockQuote {
        /// The content of the quote.
        content: Sections<'a>,
    },

    /// A code block.
    Code {
        /// The text of the section.
        text: Text<'a>,
    },

    /// A heading section.
    Heading {
        /// The text of the section.
        text: Text<'a>,

        /// The heading level.
        level: u8,
    },

    /// A collection of list items.
    List {
        /// The content of the item.
        content: Sections<'a>,
    },

    /// A list item in an ordered list.
    ListItemOrdered {
        /// The content of the item.
        content: Sections<'a>,

        /// The ordinal of this item.
        ordinal: usize,

        /// The delimiter.
        delimiter: char,
    },

    /// A list item in an unordered list.
    ListItemUnordered {
        /// The content of the item.
        content: Sections<'a>,

        /// The bullet marker.
        bullet: char,
    },

    /// A paragraph.
    Paragraph {
        /// The items.
        content: Content<'a>,
    },

    /// A table.
    Table {
        /// The table cells, as the cells of a row wrapped in a list of rows.
        rows: Vec<TableRow<'a>>,
    },

    /// A thematic break
    ThematicBreak,
}

impl<'a> Section<'a> {
    /// The number of cells each level of indentaion provides.
    pub const INDENT: u16 = 4;
}

/// A list of footnotes.
#[derive(Clone, Debug, Default)]
pub struct Footnotes<'a> {
    /// A set of references for the current page.
    references: HashSet<String>,

    /// The actual data.
    data: Vec<(String, Option<Sections<'a>>)>,
}

impl<'a> Footnotes<'a> {
    /// The characters used for numeric superscript.
    const SUPERSCRIPTS: [char; 10] = ['⁰', '¹', '²', '³', '⁴', '⁵', '⁶', '⁷', '⁸', '⁹'];

    /// Adds a footnote reference.
    ///
    /// The return value is its index.
    ///
    /// # Arguments
    /// *  `name` - The footnote name.
    pub fn reference(&mut self, name: &str) -> usize {
        self.references.insert(name.into());
        if let Some(index) = self.data.iter().position(|(n, _)| name == n) {
            index
        } else {
            self.data.push((name.into(), None));
            self.data.len() - 1
        }
    }

    /// Declares a footnote
    ///
    /// The return value is its index.
    ///
    /// # Arguments
    /// *  `name` - The footnote name.
    /// *  `sections` - The footnote declaration.
    pub fn definition(&mut self, name: &str, sections: Sections<'a>) -> usize {
        if let Some(index) = self.data.iter().position(|(n, _)| name == n) {
            self.data[index].1 = Some(sections);
            index
        } else {
            self.data.push((name.into(), Some(sections)));
            self.data.len() - 1
        }
    }

    /// Locates a footnote by index and returns its declaration.
    ///
    /// # Arguments
    /// *  `index` - The footnote index.
    pub fn lookup(&self, index: usize) -> Option<&Sections<'a>> {
        self.data
            .get(index)
            .and_then(|(_, section)| section.as_ref())
    }

    /// Extracts the currently seen references and clears the list.
    pub fn extract_references(&mut self) -> Vec<usize> {
        let mut indices = self
            .references
            .iter()
            .filter_map(|name| self.data.iter().position(|(n, _)| name == n))
            .collect::<Vec<_>>();
        indices.sort();

        self.references.clear();
        indices
    }

    /// Converts an index to a superscript string.
    ///
    /// # Arguments
    /// *  `index` - The index to convert.
    pub fn index_to_superscript(index: usize) -> String {
        let mut current = index + 1;
        let mut result = Vec::new();
        while current > 0 {
            let i = current % 10;
            current /= 10;
            result.insert(0, Self::SUPERSCRIPTS[i]);
        }
        result.iter().collect()
    }
}

/// A row in a table.
#[derive(Clone, Debug)]
pub struct TableRow<'a> {
    /// Whether this row is the header row.
    header: bool,

    /// The cells.
    cells: Vec<Text<'a>>,
}

impl<'a> TableRow<'a> {
    /// Creates a new table row.
    ///
    /// # Arguments
    /// *  `header` - Whether to create a header row.
    pub fn new(header: bool) -> Self {
        Self {
            header,
            cells: Vec::new(),
        }
    }

    /// Whether this row is a header row.
    pub fn header(&self) -> bool {
        self.header
    }

    /// The cells of this row.
    pub fn cells(&self) -> &[Text<'a>] {
        &self.cells
    }

    /// Adds a new cell to this row.
    ///
    /// # Arguments
    /// *  `cell` - The cell to add.
    pub fn push(&mut self, cell: Text<'a>) {
        self.cells.push(cell)
    }
}

/// A wrapper around the [ratatui_image::protocol::Protocol] type.
#[derive(Clone)]
pub struct ImageData {
    /// The image size, in pixels.
    size: (u32, u32),

    /// The image height, in lines.
    height: u16,

    /// The stateful image protocol.
    pub(crate) protocol: Arc<Mutex<ratatui_image::thread::ThreadProtocol>>,

    /// The last size reported by the stateful protocol.
    pub(crate) previous_size: Arc<Mutex<Size>>,
}

impl ImageData {
    /// The size of this image, expressed in pixels.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The height of this image, expressed in lines.
    pub fn height(&self) -> u16 {
        self.height
    }
}

impl ::std::fmt::Debug for ImageData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ImageData {{ size: {:?}, ... }}", self.size)
    }
}

/// Actual content.
#[derive(Clone, Debug)]
pub enum Content<'a> {
    /// A text block.
    Text(Text<'a>),

    /// An image.
    Image {
        /// The image
        image: ImageData,

        /// The title.
        title: Option<String>,

        /// The alt text.
        alt: Option<Text<'a>>,
    },
}

impl<'a> From<Inline<'a>> for Content<'a> {
    fn from(value: Inline<'a>) -> Self {
        match value {
            Inline::Text(spans) => Content::Text(Line::from(spans).into()),
            Inline::Image(image, title, alt) => Content::Image {
                image,
                title,
                alt: alt.and_then(|alt| alt.as_text()),
            },
        }
    }
}

/// A collection of inline elements used during building.
#[derive(Clone, Debug)]
pub struct Inlines<'a>(Vec<Inline<'a>>);

impl<'a> Inlines<'a> {
    /// Converts this collection of inlines to content.
    fn as_content(self) -> Vec<Content<'a>> {
        self.0.into_iter().map(Into::into).collect()
    }

    /// Attempts to convert this collection of inlines to a single text block.
    ///
    /// This will succed only if this collection contains a single text element.
    fn as_text(mut self) -> Option<Text<'a>> {
        match (self.0.len(), self.0.pop()) {
            (0, _) => Some(Line::from("").into()),
            (1, Some(Inline::Text(spans))) => Some(Line::from(spans).into()),
            _ => None,
        }
    }
}

impl<'a> From<Vec<Inline<'a>>> for Inlines<'a> {
    fn from(value: Vec<Inline<'a>>) -> Self {
        Self(value)
    }
}

impl<'a> Inlines<'a> {
    /// Creates a visual from a list of nodes.
    ///
    /// # Arguments
    /// *  `context` - The context used during transform.
    /// *  `nodes` - The source nodes.
    /// *  `style` - The current style.
    fn from_nodes(
        context: &mut Context,
        nodes: impl Iterator<Item = &'a Node<'a, RefCell<Ast>>>,
        style: Style,
    ) -> Result<Self, Error> {
        let mut me = Self(Vec::new());
        me.append(context, nodes, style)?;
        Ok(me)
    }

    /// handles all children of an inline element.
    ///
    /// # Arguments
    /// *  `context` - The context used during transform.
    /// *  `nodes` - The source nodes.
    /// *  `style` - The current style.
    fn append(
        &mut self,
        context: &mut Context,
        nodes: impl Iterator<Item = &'a Node<'a, RefCell<Ast>>>,
        style: Style,
    ) -> Result<(), Error> {
        for node in nodes {
            self.extend(context, node, style)?;
        }
        Ok(())
    }

    /// Adds a image to the last item in this collection.
    ///
    /// # Arguments
    /// *  `image` - The loaded image data.
    /// *  `title` - The image title.
    /// *  `alt` - The image alt text.
    fn push_image(&mut self, image: ImageData, title: Option<String>, alt: Option<Inlines<'a>>) {
        self.0.push(Inline::Image(image, title, alt));
    }

    /// Adds a span to the last item in this collection.
    ///
    /// # Arguments
    /// *  `span` - Tha span to add.
    fn push_span(&mut self, span: Span<'a>) {
        if let Some(Inline::Text(spans)) = self.0.last_mut() {
            spans.push(span);
        } else {
            self.0.push(Inline::Text(vec![span]));
        }
    }

    /// Handles a single inline element.
    ///
    /// # Arguments
    /// *  `context` - The context used during transform.
    /// *  `source` - The element to handle.
    /// *  `style` - The current style.
    fn extend(
        &mut self,
        context: &mut Context,
        source: &'a Node<'a, RefCell<Ast>>,
        style: Style,
    ) -> Result<(), Error> {
        use NodeValue::*;
        let node = &source.data.borrow().value;
        match node {
            Code(code) => {
                self.0.push(Span::raw(code.literal.to_owned()).into());
                Ok(())
            }

            Emph(_) => self.append(
                context,
                source.children(),
                style.add_modifier(Modifier::ITALIC),
            ),

            FootnoteReference(footnote) => {
                let index = context.footnotes.reference(&footnote.name);
                self.push_span(Footnotes::index_to_superscript(index).to_string().into());
                Ok(())
            }

            Image(node) => {
                let dynamic_image = ImageReader::open(&node.url)
                    .map_err(|e| format!("failed to open image: {e}"))
                    .and_then(|buffer| {
                        buffer
                            .decode()
                            .map_err(|e| format!("failed to decode image: {e}"))
                    })
                    .map_err(|message| Error::InvalidImage {
                        message,
                        source: node.url.to_owned(),
                        line: source.data.borrow().sourcepos.start.line as u32,
                    })?;
                self.push_image(
                    context.image.image(dynamic_image)?,
                    if !node.title.is_empty() {
                        Some(node.title.to_owned())
                    } else {
                        None
                    },
                    if source.children().count() > 0 {
                        Some(Inlines::from_nodes(
                            context,
                            source.children(),
                            Style::new(),
                        )?)
                    } else {
                        None
                    },
                );
                Ok(())
            }

            LineBreak => {
                self.0.push(Span::raw("\n").into());
                Ok(())
            }

            Link(link) => {
                self.append(
                    context,
                    source.children(),
                    style.add_modifier(Modifier::UNDERLINED).fg(Color::Blue),
                )?;
                self.push_span(Span::styled(format!(" <{}>", link.url), style).into());
                Ok(())
            }

            SoftBreak => {
                self.push_span(Span::raw(" ").into());
                Ok(())
            }

            Strong(_) => self.append(
                context,
                source.children(),
                style.add_modifier(Modifier::BOLD),
            ),

            Strikethrough(_) => {
                self.append(
                    context,
                    source.children(),
                    style.add_modifier(Modifier::CROSSED_OUT),
                )?;
                Ok(())
            }

            Text(text) => {
                self.push_span(Span::styled(text.to_owned(), style).into());
                Ok(())
            }

            // TODO: Enable superscript and handle it
            Superscript => Err(Error::UnsupportedElement {
                node: node.clone(),
                line: source.data.borrow().sourcepos.start.line as u32,
            }),

            // TODO: Enable task item lists and handle them
            TaskItem(_) => Err(Error::UnsupportedElement {
                node: node.clone(),
                line: source.data.borrow().sourcepos.start.line as u32,
            }),

            // These are not supported
            HtmlInline(_) => Err(Error::UnsupportedElement {
                node: node.clone(),
                line: source.data.borrow().sourcepos.start.line as u32,
            }),

            _ => Err(Error::UnsupportedElement {
                node: node.clone(),
                line: source.data.borrow().sourcepos.start.line as u32,
            }),
        }
    }
}

/// A visual item.
#[derive(Clone, Debug)]
pub enum Inline<'a> {
    /// A text item.
    Text(Vec<Span<'a>>),

    /// An image item with a title and an alt text.
    Image(ImageData, Option<String>, Option<Inlines<'a>>),
}

impl<'a> From<String> for Inline<'a> {
    fn from(value: String) -> Self {
        Self::Text(vec![value.into()])
    }
}

impl<'a> From<Span<'a>> for Inline<'a> {
    fn from(value: Span<'a>) -> Self {
        Self::Text(vec![value])
    }
}

/// Converts a _syntect_ colour to a _tui_ colour.
///
/// # Arguments
/// *  `color` - The colour to convert.
pub fn color(color: &SyntectColor) -> Color {
    Color::Rgb(color.r, color.g, color.b)
}

/// Converts a _syntect_ colour to an _image_ colour.
///
/// # Arguments
/// *  `color` - The colour to convert.
pub fn image_color(color: &SyntectColor) -> Rgba<u8> {
    [color.r, color.g, color.b, 255].into()
}

/// Converts a collection of markdown AST nodes to sections.
///
/// # Arguments
/// *  `context` - The context used during transform.
/// *  `nodes` - The nodes to style.
/// *  `style` - The current style.
fn sections<'a>(
    context: &mut Context<'a>,
    source: &'a Node<'a, RefCell<Ast>>,
    target: &mut Vec<Section<'a>>,
    style: Style,
) -> Result<(), Error> {
    for source in source.children() {
        section(context, source, target, style)?;
    }
    Ok(())
}

/// Handles a single block element.
///
/// # Arguments
/// *  `context` - The context used during transform.
/// *  `source` - The element to handle.
/// *  `target` - A target `Vec` for generated spans.
/// *  `style` - The current style.
fn section<'a>(
    context: &mut Context<'a>,
    source: &'a Node<'a, RefCell<Ast>>,
    target: &mut Vec<Section<'a>>,
    style: Style,
) -> Result<(), Error> {
    let node = &source.data.borrow().value;
    match node {
        NodeValue::BlockQuote => {
            let mut content = Vec::new();
            sections(
                context,
                source,
                &mut content,
                style
                    .add_modifier(Modifier::DIM)
                    .add_modifier(Modifier::ITALIC),
            )?;
            let content = content.into();
            target.push(Section::BlockQuote { content });
            Ok(())
        }

        NodeValue::CodeBlock(code) => {
            let syntax = context
                .syntax_set
                .find_syntax_by_token(&code.info)
                .unwrap_or_else(|| context.syntax_set.find_syntax_plain_text());
            let text = code.literal.to_owned();
            let mut h = HighlightLines::new(syntax, &context.theme);
            let lines = LinesWithEndings::from(&text)
                .map(|line| {
                    h.highlight_line(line, &context.syntax_set).map(|line| {
                        line.iter()
                            .map(|(style, text)| {
                                let mut s = Style::default()
                                    .fg(color(&style.foreground))
                                    .bg(color(&style.background));
                                if style.font_style.contains(FontStyle::BOLD) {
                                    s = s.add_modifier(Modifier::BOLD);
                                }
                                if style.font_style.contains(FontStyle::ITALIC) {
                                    s = s.add_modifier(Modifier::ITALIC);
                                }
                                if style.font_style.contains(FontStyle::UNDERLINE) {
                                    s = s.add_modifier(Modifier::UNDERLINED);
                                }

                                Span::styled(text.to_string() + "\n", s)
                            })
                            .collect()
                    })
                })
                .collect::<Result<Vec<_>, _>>();
            let text = match lines {
                Ok(lines) => lines.into(),
                Err(_) => Text::raw(text),
            };
            target.push(Section::Code { text });
            Ok(())
        }

        NodeValue::FrontMatter(_) => Ok(()),

        NodeValue::FootnoteDefinition(footnote) => {
            let mut content = Vec::new();
            sections(
                context,
                source,
                &mut content,
                style.add_modifier(Modifier::DIM),
            )?;
            let content = content.into();
            context.footnotes.definition(&footnote.name, content);
            Ok(())
        }

        NodeValue::Heading(heading) => {
            let text = Inlines::from_nodes(
                context,
                source.children(),
                style.add_modifier(Modifier::UNDERLINED),
            )?
            .as_text()
            .ok_or(Error::UnsupportedElement {
                node: node.clone(),
                line: source.data.borrow().sourcepos.start.line as u32,
            })?;
            let level = heading.level;
            target.push(Section::Heading { text, level });
            Ok(())
        }

        NodeValue::Item(item) => {
            let mut content = Vec::new();
            sections(context, source, &mut content, style)?;
            let content = Sections::from(content);
            target.push(match item.list_type {
                ListType::Ordered => Section::ListItemOrdered {
                    content,
                    ordinal: 0,
                    delimiter: match item.delimiter {
                        ListDelimType::Period => '.',
                        ListDelimType::Paren => ')',
                    },
                },
                ListType::Bullet => Section::ListItemUnordered {
                    content,
                    bullet: item.bullet_char.into(),
                },
            });
            Ok(())
        }

        NodeValue::List(list) => {
            let mut content = Vec::new();
            sections(context, source, &mut content, style)?;
            let mut content = Sections::from(content);
            content.inner_margin = 0;
            content.list_item_reorder(list.start);
            target.push(Section::List { content });
            Ok(())
        }

        NodeValue::Paragraph => {
            let contents = Inlines::from_nodes(context, source.children(), style)?.as_content();
            target.extend(
                contents
                    .into_iter()
                    .map(|content| Section::Paragraph { content }),
            );
            Ok(())
        }

        NodeValue::Table(_) => {
            target.push(Section::Table { rows: Vec::new() });
            sections(context, source, target, style)?;
            Ok(())
        }

        NodeValue::TableCell => {
            if let Some(row) = target.last_mut().and_then(|s| {
                if let Section::Table { rows, .. } = s {
                    rows.last_mut()
                } else {
                    None
                }
            }) {
                let text = Inlines::from_nodes(context, source.children(), style)?
                    .as_text()
                    .ok_or(Error::UnsupportedElement {
                        node: node.clone(),
                        line: source.data.borrow().sourcepos.start.line as u32,
                    })?;
                row.push(text);
            }
            Ok(())
        }

        NodeValue::TableRow(v) => {
            if let Some(Section::Table { rows, .. }) = target.last_mut() {
                rows.push(TableRow::new(v.header));
                sections(context, source, target, style)?;
            }
            Ok(())
        }

        NodeValue::ThematicBreak(_) => {
            target.push(Section::ThematicBreak);
            Ok(())
        }

        // TODO: Enable description lists and handle them
        NodeValue::DescriptionDetails
        | NodeValue::DescriptionItem(_)
        | NodeValue::DescriptionTerm => Err(Error::UnsupportedElement {
            node: node.clone(),
            line: source.data.borrow().sourcepos.start.line as u32,
        }),

        // These are not supported
        NodeValue::HtmlBlock(_) => Err(Error::UnsupportedElement {
            node: node.clone(),
            line: source.data.borrow().sourcepos.start.line as u32,
        }),

        _ => Err(Error::UnsupportedElement {
            node: node.clone(),
            line: source.data.borrow().sourcepos.start.line as u32,
        }),
    }
}
