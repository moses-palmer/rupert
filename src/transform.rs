use std::{cell::RefCell, collections::HashSet, ops::Deref};

use comrak::{
    arena_tree::Node,
    nodes::{Ast, ListDelimType, ListType, NodeValue},
};

use syntect::{
    easy::HighlightLines,
    highlighting::{Color as SyntectColor, FontStyle, Theme, ThemeSet},
    parsing::SyntaxSet,
    util::LinesWithEndings,
};

use ratatui::{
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
        text: Vec<Span<'a>>,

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
        /// The text of the section.
        text: Text<'a>,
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

/// The context used during transform.
pub struct Context<'a> {
    /// The footnotes on the current page.
    pub footnotes: Footnotes<'a>,

    /// The known language syntaxes.
    pub syntax_set: SyntaxSet,

    /// The known language syntax highlighting themes.
    pub theme: Theme,
}

impl<'a> Context<'a> {
    /// Constructs an empty context.
    pub fn empty() -> Result<Self, Error> {
        Ok(Context {
            footnotes: Default::default(),
            syntax_set: SyntaxSet::load_defaults_newlines(),
            theme: ThemeSet::load_defaults()
                .themes
                .remove("base16-ocean.dark")
                .ok_or_else(|| Error::Context {
                    message: format!("failed to load theme"),
                })?,
        })
    }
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

/// Converts a _syntect_ colour to a _tui_ colour.
///
/// # Arguments
/// *  `color` - The colour to convert.
pub fn color(color: &SyntectColor) -> Color {
    Color::Rgb(color.r, color.g, color.b)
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
            let text = root_inlines(
                context,
                source.children(),
                style.add_modifier(Modifier::UNDERLINED),
            )?;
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
            let text = Line::from(root_inlines(context, source.children(), style)?).into();
            target.push(Section::Paragraph { text });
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
                let text = Line::from(root_inlines(context, source.children(), style)?).into();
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

/// Handles all children of a node as inline elements.
///
/// # Arguments
/// *  `context` - The context used during transform.
/// *  `source` - The element to handle.
/// *  `style` - The current style.
fn root_inlines<'a>(
    context: &mut Context,
    nodes: impl Iterator<Item = &'a Node<'a, RefCell<Ast>>>,
    style: Style,
) -> Result<Vec<Span<'a>>, Error> {
    nodes.fold(Ok(Vec::new()), |target, source| {
        target.and_then(|mut target| {
            inline(context, source, &mut target, style)?;
            Ok(target)
        })
    })
}

/// Handles all children of a node as inline elements.
///
/// # Arguments
/// *  `context` - The context used during transform.
/// *  `source` - The element to handle.
/// *  `target` - A target `Vec` for generated spans.
/// *  `style` - The current style.
fn inlines<'a>(
    context: &mut Context,
    source: &'a Node<'a, RefCell<Ast>>,
    target: &mut Vec<Span<'a>>,
    style: Style,
) -> Result<(), Error> {
    for source in source.children() {
        inline(context, source, target, style)?;
    }
    Ok(())
}

/// Handles a single inline element.
///
/// # Arguments
/// *  `context` - The context used during transform.
/// *  `source` - The element to handle.
/// *  `target` - A target `Vec` for generated spans.
/// *  `style` - The current style.
fn inline<'a>(
    context: &mut Context,
    source: &'a Node<'a, RefCell<Ast>>,
    target: &mut Vec<Span<'a>>,
    style: Style,
) -> Result<(), Error> {
    use NodeValue::*;
    let node = &source.data.borrow().value;
    match node {
        Code(code) => {
            target.push(Span::raw(code.literal.to_owned()));
            Ok(())
        }

        Emph(_) => {
            inlines(
                context,
                source,
                target,
                style.add_modifier(Modifier::ITALIC),
            )?;
            Ok(())
        }

        FootnoteReference(footnote) => {
            let index = context.footnotes.reference(&footnote.name);
            target.push(Footnotes::index_to_superscript(index).to_string().into());
            Ok(())
        }

        LineBreak => {
            target.push(Span::raw("\n"));
            Ok(())
        }

        Link(link) => {
            inlines(
                context,
                source,
                target,
                style.add_modifier(Modifier::UNDERLINED).fg(Color::Blue),
            )?;
            target.push(Span::styled(format!(" <{}>", link.url), style));
            Ok(())
        }

        SoftBreak => {
            target.push(Span::raw(" "));
            Ok(())
        }

        Strong(_) => {
            inlines(context, source, target, style.add_modifier(Modifier::BOLD))?;
            Ok(())
        }

        Strikethrough(_) => {
            inlines(
                context,
                source,
                target,
                style.add_modifier(Modifier::CROSSED_OUT),
            )?;
            Ok(())
        }

        Text(text) => {
            target.push(Span::styled(text.to_owned(), style));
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
        HtmlInline(_) | Image(_) => Err(Error::UnsupportedElement {
            node: node.clone(),
            line: source.data.borrow().sourcepos.start.line as u32,
        }),

        _ => Err(Error::UnsupportedElement {
            node: node.clone(),
            line: source.data.borrow().sourcepos.start.line as u32,
        }),
    }
}
