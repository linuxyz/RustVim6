//! A compact Vim-compatible regular-expression engine.
//!
//! This is the engine behind '=~' / '!~', ':s', ':g', search addresses,
//! syntax highlighting and 'taglist()'.  It implements a practical subset of
//! Vim's regexp dialect (see vim's regexp.c / regexp_bt.c) with a
//! backtracking matcher:
//!
//! * literals, '.', '*' (any number), '\+', '\?', '\=' (0 or 1),
//!   '\{n,m}' and the non-greedy '\{-n,m}' family;
//! * '^' / '$' (line anchors), '\<', '\>', '\zs', '\ze', '\%^', '\%$';
//! * character classes with ranges, negation, POSIX '[:name:]' groups and the
//!   predefined classes \d \D \s \S \w \W \x \X \o \O \h \H \p \P \a \A
//!   \l \L \u \U \f \F (plus \i / \I / \k / \K approximations);
//! * capturing groups '\(...\)', non-capturing '\%(...)', alternation '\|',
//!   back-references \1..\9, look-ahead '\@=' / '\@!';
//! * multiline atoms: '\_.' (any character or end-of-line), the '\_x' class
//!   forms, '\_[' collections, '\_^' / '\_$', and '\n';
//! * magic levels \v (very magic), \m (magic, the default), \M (nomagic) and
//!   \V (very nomagic).  As in Vim the change applies to the rest of the
//!   pattern; a following '(' is therefore a group in very magic, while in
//!   very nomagic the parentheses are literal;
//! * \c / \C to force case-insensitive / case-sensitive matching.
//!
//! Matching is leftmost-first with full backtracking; zero-width items never
//! make a repetition loop forever, and an internal step budget keeps
//! pathological patterns from hanging.
//!
//! Known deviations from Vim (see also docs/compat_deviations.md):
//! look-behind '\@<=' / '\@<!' and atomic '\@>' are accepted but treated as
//! zero-width no-ops, '\z1'..'\z9' extmatches are no-ops, '~' is a literal,
//! the '\%l' / '\%c' / '\%V' position atoms are not implemented, a repeat
//! minimum above 1000 never matches, a finite maximum above 1000 is capped
//! at 1000, only the first 64 capturing groups are recorded, and inside a
//! collection '\d' etc. are class shorthands unless digits follow (where Vim
//! reads a character code).

use std::cell::{Cell, RefCell};
use std::sync::Arc;

/// Largest repeat count the matcher will run. A minimum above this never
/// matches; a finite maximum above this is capped here. Repeats are counted
/// loops, not unrolled copies, so nesting cannot blow up the program.
const MAX_REPEAT: u32 = 1000;
/// Maximum group nesting depth (guards the recursive-descent parser).
const MAX_NEST: usize = 128;
/// Capturing groups past this are still matched, but they are not recorded
/// and do not enlarge the backtracking state.
const MAX_GROUPS: usize = 64;
/// Base and per-character step budgets for one search.
const START_BUDGET: u64 = 100_000;
const BUDGET_PER_CHAR: u64 = 20;
const MAX_BUDGET: u64 = 2_000_000;
/// Heap budget for saved backtracking states. Crossing it fails the whole
/// search. It is large enough for a long `a*` or `.*` on a line with no
/// captures, and small enough that a star plus a full capture vector cannot
/// grow to gigabytes. Alternatives are never discarded to stay under it.
const MAX_STACK_BYTES: usize = 32 * 1024 * 1024;
/// How many compiled patterns to reuse. Syntax highlighting and `:s` search
/// the same pattern once per line.
const CACHE_CAP: usize = 48;
/// Patterns longer than this are compiled every time, so a huge pattern
/// cannot pin itself in the cache.
const CACHE_MAX_PATTERN: usize = 4 * 1024;

// ---------------------------------------------------------------- magic levels

/// The magic level requested by \v, \m, \M or \V.  The ordering matters:
/// anything at or above On makes '.', '[' and '*' special, anything at or
/// above Off keeps '^' and '$' magic, and only All makes '(){}|+?=' magic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Magic {
    None = 0,
    Off = 1,
    On = 2,
    All = 3,
}

// --------------------------------------------------------------- compiled form

#[derive(Clone, Debug)]
enum Inst {
    Char(char),
    /// '.' : any character except a newline.
    Any,
    /// '\_.' : any character including a newline.
    AnyNl,
    Class(Class),
    /// '^' in the current mode (string start, or line start in multiline mode).
    StartLine,
    /// '$' in the current mode.
    EndLine,
    /// '\_^' : start of a line regardless of mode.
    StartLineAny,
    /// '\_$' : end of a line regardless of mode.
    EndLineAny,
    StartText,
    EndText,
    WordStart,
    WordEnd,
    /// Store the current position in a capture slot.
    Save(usize),
    /// '\zs' : set the reported start of the match.
    Zs,
    /// '\ze' : set the reported end of the match.
    Ze,
    /// Try the first target first, then the second one.
    Split(usize, usize),
    Jmp(usize),
    /// '\1'..'\9' : match the text of group 0..8 (zero based).
    Backref(usize),
    /// '\@=' / '\@!' with a subprogram ending in Accept.
    Look {
        positive: bool,
        prog: usize,
    },
    /// Remember the current position for an empty-match loop guard.
    Mark(usize),
    /// Jump back if the position advanced since Mark, otherwise fall through.
    Progress {
        slot: usize,
        back: usize,
    },
    /// Set an aux slot to zero. The counter of a counted repeat.
    Reset(usize),
    /// Add one to an aux slot, saturating at the top of `usize`.
    Inc(usize),
    /// Jump to `then_pc` when `aux[slot] < limit`, otherwise to `else_pc`.
    IfLt {
        slot: usize,
        limit: u32,
        then_pc: usize,
        else_pc: usize,
    },
    /// This alternative cannot match.
    Fail,
    Accept,
}

// ---------------------------------------------------------------------- parser

#[derive(Clone, Debug)]
enum Node {
    Char(char),
    Any {
        nl: bool,
    },
    Class(Class),
    Caret,
    Dollar,
    CaretAny,
    DollarAny,
    StartText,
    EndText,
    WordStart,
    WordEnd,
    Group {
        cap: Option<usize>,
        branches: Vec<Vec<Node>>,
    },
    Repeat {
        node: Box<Node>,
        lo: u32,
        hi: u32,
        greedy: bool,
    },
    Backref(usize),
    Look {
        positive: bool,
        node: Box<Node>,
    },
    Zs,
    Ze,
    Noop,
}

#[derive(Clone, Debug)]
struct Class {
    items: Vec<ClassItem>,
    negated: bool,
    /// Set by the '\_' prefix: the class also matches an end-of-line.
    with_nl: bool,
}

impl Class {
    fn single(item: ClassItem) -> Self {
        Self {
            items: vec![item],
            negated: false,
            with_nl: false,
        }
    }

    fn single_nl(item: ClassItem) -> Self {
        Self {
            items: vec![item],
            negated: false,
            with_nl: true,
        }
    }
}

#[derive(Clone, Debug)]
enum ClassItem {
    Char(char),
    Range(char, char),
    Digit,
    NotDigit,
    Word,
    NotWord,
    Space,
    NotSpace,
    Hex,
    NotHex,
    Octal,
    NotOctal,
    Head,
    NotHead,
    /// Printable character.
    Printable,
    /// Printable but not a digit (vim's '\P').
    NotPrintable,
    Alpha,
    NotAlpha,
    Lower,
    NotLower,
    Upper,
    NotUpper,
    FileName,
    NotFileName,
    Blank,
    Cntrl,
    Graph,
    Punct,
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_file_name_char(c: char) -> bool {
    c.is_alphanumeric() || "._-~".contains(c)
}

/// Vim's '\s' is space and tab (we also accept CR / VT / FF); end-of-line is
/// deliberately excluded so that the plain classes stay line oriented.
fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\u{b}' | '\u{c}')
}

fn class_from_letter(c: char) -> Option<ClassItem> {
    Some(match c {
        'd' => ClassItem::Digit,
        'D' => ClassItem::NotDigit,
        'w' | 'i' | 'k' => ClassItem::Word,
        'W' | 'I' | 'K' => ClassItem::NotWord,
        's' => ClassItem::Space,
        'S' => ClassItem::NotSpace,
        'x' => ClassItem::Hex,
        'X' => ClassItem::NotHex,
        'o' => ClassItem::Octal,
        'O' => ClassItem::NotOctal,
        'h' => ClassItem::Head,
        'H' => ClassItem::NotHead,
        'p' => ClassItem::Printable,
        'P' => ClassItem::NotPrintable,
        'a' => ClassItem::Alpha,
        'A' => ClassItem::NotAlpha,
        'l' => ClassItem::Lower,
        'L' => ClassItem::NotLower,
        'u' => ClassItem::Upper,
        'U' => ClassItem::NotUpper,
        'f' => ClassItem::FileName,
        'F' => ClassItem::NotFileName,
        _ => return None,
    })
}

fn class_item_matches(item: &ClassItem, c: char) -> bool {
    match item {
        ClassItem::Char(x) => *x == c,
        ClassItem::Range(a, b) => *a <= c && c <= *b,
        ClassItem::Digit => c.is_ascii_digit(),
        ClassItem::NotDigit => !c.is_ascii_digit(),
        ClassItem::Word => is_word_char(c),
        ClassItem::NotWord => !is_word_char(c),
        ClassItem::Space => is_space(c),
        ClassItem::NotSpace => !is_space(c) && c != '\n',
        ClassItem::Hex => c.is_ascii_hexdigit(),
        ClassItem::NotHex => !c.is_ascii_hexdigit(),
        ClassItem::Octal => ('0'..='7').contains(&c),
        ClassItem::NotOctal => !('0'..='7').contains(&c),
        ClassItem::Head => c.is_alphabetic() || c == '_',
        ClassItem::NotHead => !(c.is_alphabetic() || c == '_'),
        ClassItem::Printable => !c.is_control(),
        ClassItem::NotPrintable => !c.is_control() && !c.is_ascii_digit(),
        ClassItem::Alpha => c.is_alphabetic(),
        ClassItem::NotAlpha => !c.is_alphabetic(),
        ClassItem::Lower => c.is_lowercase(),
        ClassItem::NotLower => !c.is_lowercase(),
        ClassItem::Upper => c.is_uppercase(),
        ClassItem::NotUpper => !c.is_uppercase(),
        ClassItem::FileName => is_file_name_char(c),
        ClassItem::NotFileName => !is_file_name_char(c),
        ClassItem::Blank => c == ' ' || c == '\t',
        ClassItem::Cntrl => c.is_control(),
        ClassItem::Graph => !c.is_control() && c != ' ',
        ClassItem::Punct => {
            !c.is_alphanumeric() && !c.is_whitespace() && !c.is_control() && c != '\n'
        }
    }
}

fn class_items_match(items: &[ClassItem], c: char) -> bool {
    items.iter().any(|item| class_item_matches(item, c))
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
    magic: Magic,
    saw_icase: bool,
    saw_noicase: bool,
    ngroups: usize,
    depth: usize,
}

impl Parser {
    fn new(src: &str) -> Self {
        Self {
            chars: src.chars().collect(),
            pos: 0,
            magic: Magic::On,
            saw_icase: false,
            saw_noicase: false,
            ngroups: 0,
            depth: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, off: usize) -> Option<char> {
        self.chars.get(self.pos + off).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    // --------------------------------------------------- magic-level helpers

    fn at_alt(&self) -> bool {
        if self.magic == Magic::All {
            self.peek() == Some('|')
        } else {
            self.peek() == Some('\\') && self.peek_at(1) == Some('|')
        }
    }

    fn eat_alt(&mut self) {
        self.pos += if self.magic == Magic::All { 1 } else { 2 };
    }

    fn at_close(&self) -> bool {
        if self.magic == Magic::All {
            self.peek() == Some(')')
        } else {
            self.peek() == Some('\\') && self.peek_at(1) == Some(')')
        }
    }

    fn eat_close(&mut self) {
        if self.at_close() {
            self.pos += if self.magic == Magic::All { 1 } else { 2 };
        }
    }

    /// Handle \c, \C and the magic switches anywhere in the pattern.  These
    /// never produce a node and do not count as the first atom of a branch.
    fn eat_flags(&mut self) -> bool {
        if self.peek() != Some('\\') {
            return false;
        }
        let Some(flag) = self.peek_at(1) else {
            return false;
        };
        match flag {
            'c' => self.saw_icase = true,
            'C' => self.saw_noicase = true,
            'v' => self.magic = Magic::All,
            'm' => self.magic = Magic::On,
            'M' => self.magic = Magic::Off,
            'V' => self.magic = Magic::None,
            'Z' => {}
            _ => return false,
        }
        self.pos += 2;
        true
    }

    /// True when the '$' at self.pos is at the end of its branch (Vim only
    /// treats it as an anchor there).  Case / magic flags in between count as
    /// transparent.
    fn dollar_is_end(&self) -> bool {
        if self.magic == Magic::All {
            return true;
        }
        if self.magic < Magic::Off {
            return false;
        }
        let mut i = self.pos + 1;
        while let (Some('\\'), Some('c' | 'C' | 'm' | 'M' | 'v' | 'V' | 'Z')) =
            (self.chars.get(i).copied(), self.chars.get(i + 1).copied())
        {
            i += 2;
        }
        match self.chars.get(i).copied() {
            None => true,
            Some('\\') => matches!(
                self.chars.get(i + 1).copied(),
                Some('|') | Some(')') | Some('n') | Some('&')
            ),
            _ => false,
        }
    }

    // ------------------------------------------------------------- structure

    fn parse_alt(&mut self) -> Vec<Vec<Node>> {
        let mut branches = vec![self.parse_concat()];
        while self.at_alt() {
            self.eat_alt();
            branches.push(self.parse_concat());
        }
        branches
    }

    fn parse_concat(&mut self) -> Vec<Node> {
        let mut nodes: Vec<Node> = Vec::new();
        loop {
            if self.eat_flags() {
                continue;
            }
            if self.pos >= self.chars.len() || self.at_alt() || self.at_close() {
                break;
            }
            let at_start = nodes.is_empty() || matches!(nodes.last(), Some(Node::Char('\n')));
            let Some((node, quantifiable)) = self.parse_atom(at_start) else {
                break;
            };
            let node = if quantifiable {
                self.parse_quantifiers(node)
            } else {
                node
            };
            nodes.push(node);
        }
        nodes
    }

    fn parse_atom(&mut self, at_start: bool) -> Option<(Node, bool)> {
        let c = self.peek()?;
        match c {
            '\\' => {
                self.pos += 1;
                self.parse_backslash_atom()
            }
            '.' => {
                self.pos += 1;
                if self.magic >= Magic::On {
                    Some((Node::Any { nl: false }, true))
                } else {
                    Some((Node::Char('.'), true))
                }
            }
            '[' => {
                if self.magic >= Magic::On {
                    Some((self.class_node(false), true))
                } else {
                    self.pos += 1;
                    Some((Node::Char('['), true))
                }
            }
            '^' => {
                let special = if self.magic == Magic::All {
                    true
                } else {
                    self.magic >= Magic::Off && at_start
                };
                self.pos += 1;
                if special {
                    Some((Node::Caret, false))
                } else {
                    Some((Node::Char('^'), true))
                }
            }
            '$' => {
                let special = if self.magic == Magic::All {
                    true
                } else {
                    self.magic >= Magic::Off && self.dollar_is_end()
                };
                self.pos += 1;
                if special {
                    Some((Node::Dollar, false))
                } else {
                    Some((Node::Char('$'), true))
                }
            }
            '(' if self.magic == Magic::All => {
                self.pos += 1;
                Some((self.parse_group_node(true), true))
            }
            '%' if self.magic == Magic::All => {
                self.pos += 1;
                Some((self.parse_percent_node(), true))
            }
            '<' if self.magic == Magic::All => {
                self.pos += 1;
                Some((Node::WordStart, false))
            }
            '>' if self.magic == Magic::All => {
                self.pos += 1;
                Some((Node::WordEnd, false))
            }
            _ => {
                self.pos += 1;
                Some((Node::Char(c), true))
            }
        }
    }

    fn parse_group_node(&mut self, capturing: bool) -> Node {
        if self.depth >= MAX_NEST {
            return Node::Noop;
        }
        self.depth += 1;
        let cap = if capturing && self.ngroups < MAX_GROUPS {
            let idx = self.ngroups;
            self.ngroups += 1;
            Some(idx)
        } else {
            None
        };
        let branches = self.parse_alt();
        self.eat_close();
        self.depth -= 1;
        Node::Group { cap, branches }
    }

    // ------------------------------------------------------------ quantifiers

    fn lookahead_at(&self) -> Option<bool> {
        if self.magic == Magic::All {
            if self.peek() == Some('@') {
                return match self.peek_at(1) {
                    Some('=') => Some(true),
                    Some('!') => Some(false),
                    _ => None,
                };
            }
            return None;
        }
        if self.peek() == Some('\\') && self.peek_at(1) == Some('@') {
            return match self.peek_at(2) {
                Some('=') => Some(true),
                Some('!') => Some(false),
                _ => None,
            };
        }
        None
    }

    /// Consume an `\@>` / `@>` atomic-group suffix.
    ///
    /// Atomicity only restricts backtracking inside the group, so treating it
    /// as a zero-width no-op keeps the set of matching positions correct for
    /// the patterns the engine supports.
    fn skip_atomic_assertion(&mut self) -> bool {
        let offset = if self.magic == Magic::All {
            if self.peek() != Some('@') {
                return false;
            }
            0
        } else {
            if self.peek() != Some('\\') {
                return false;
            }
            1
        };
        if self.peek_at(offset) != Some('@') || self.peek_at(offset + 1) != Some('>') {
            return false;
        }
        self.pos += offset + 2;
        true
    }

    /// Consume a look-behind suffix (`\@<=`, `\@<!`).
    ///
    /// The engine has no look-behind support. Dropping the assertion made
    /// `\(foo\)\@<=bar` compile to the literal `foobar`, so `:s` silently
    /// rewrote the wrong text; callers now reject the pattern up front (see
    /// [`has_unsupported_lookbehind`]) and the compiled node fails closed.
    fn skip_look_behind_assertion(&mut self) -> bool {
        let offset = if self.magic == Magic::All {
            if self.peek() != Some('@') {
                return false;
            }
            0
        } else {
            if self.peek() != Some('\\') {
                return false;
            }
            1
        };
        if self.peek_at(offset) != Some('@') || self.peek_at(offset + 1) != Some('<') {
            return false;
        }
        if !matches!(self.peek_at(offset + 2), Some('=') | Some('!')) {
            return false;
        }
        self.pos += offset + 3;
        true
    }

    fn parse_quantifiers(&mut self, mut node: Node) -> Node {
        loop {
            if self.skip_atomic_assertion() {
                continue;
            }
            if self.skip_look_behind_assertion() {
                // Fail closed instead of matching the wrong text. An empty
                // class can never match, so the whole pattern stops matching
                // (the Ex layer reports E870 first for user-visible commands).
                node = Node::Class(Class {
                    items: Vec::new(),
                    negated: false,
                    with_nl: false,
                });
                continue;
            }
            if let Some(positive) = self.lookahead_at() {
                self.pos += if self.magic == Magic::All { 2 } else { 3 };
                node = Node::Look {
                    positive,
                    node: Box::new(node),
                };
                continue;
            }
            let magic = self.magic;
            let quant = match (self.peek(), self.peek_at(1)) {
                (Some('*'), _) if magic >= Magic::On => Some(('*', 1)),
                (Some('\\'), Some('*')) if magic < Magic::On => Some(('*', 2)),
                (Some('+'), _) if magic == Magic::All => Some(('+', 1)),
                (Some('\\'), Some('+')) if magic != Magic::All => Some(('+', 2)),
                (Some('?'), _) if magic == Magic::All => Some(('?', 1)),
                (Some('\\'), Some('?')) if magic != Magic::All => Some(('?', 2)),
                (Some('='), _) if magic == Magic::All => Some(('=', 1)),
                (Some('\\'), Some('=')) if magic != Magic::All => Some(('=', 2)),
                (Some('{'), _) if magic == Magic::All => Some(('{', 1)),
                (Some('\\'), Some('{')) if magic != Magic::All => Some(('{', 2)),
                _ => None,
            };
            let Some((kind, cost)) = quant else {
                break;
            };
            match kind {
                '*' => {
                    self.pos += cost;
                    node = repeat(node, 0, u32::MAX, true);
                }
                '+' => {
                    self.pos += cost;
                    node = repeat(node, 1, u32::MAX, true);
                }
                '?' | '=' => {
                    self.pos += cost;
                    node = repeat(node, 0, 1, true);
                }
                '{' => {
                    let save = self.pos;
                    self.pos += cost;
                    match self.parse_braces() {
                        Some((lo, hi, greedy)) => node = repeat(node, lo, hi, greedy),
                        None => {
                            self.pos = save;
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
        node
    }

    fn parse_braces(&mut self) -> Option<(u32, u32, bool)> {
        let greedy = if self.peek() == Some('-') {
            self.bump();
            false
        } else {
            true
        };
        let mut min = String::new();
        while let Some(c) = self.peek().filter(|c| c.is_ascii_digit()) {
            min.push(c);
            self.bump();
        }
        let mut max = String::new();
        let mut has_comma = false;
        if self.peek() == Some(',') {
            has_comma = true;
            self.bump();
            while let Some(c) = self.peek().filter(|c| c.is_ascii_digit()) {
                max.push(c);
                self.bump();
            }
        }
        // Vim accepts both \{n,m} and \{n,m\} (read_limits allows the
        // optional backslash before the closing brace).
        let close_len = if self.peek() == Some('}') {
            1
        } else if self.peek() == Some('\\') && self.peek_at(1) == Some('}') {
            2
        } else {
            return None;
        };
        self.pos += close_len;
        // An empty minimum means zero. A number that does not fit, or that
        // asks for more than MAX_REPEAT copies, is unsatisfiable: folding it
        // to zero would make `a\{99999999999}` match the empty string.
        let lo = if min.is_empty() {
            0
        } else {
            bound_from_digits(&min, false)
        };
        let hi = if !has_comma {
            // A bare \{-} repeats zero or more times, \{-n} exactly n.
            if min.is_empty() { u32::MAX } else { lo }
        } else if max.is_empty() {
            u32::MAX
        } else {
            // A maximum above the cap is truncated, which is the documented
            // limit. A maximum that does not parse is the same case.
            bound_from_digits(&max, true)
        };
        // A reversed range is swapped, like read_limits() does, for both
        // greedy and non-greedy forms. An unsatisfiable minimum is not
        // swapped into a range the engine would actually run.
        if hi != u32::MAX && lo > hi && lo <= MAX_REPEAT {
            Some((hi, lo, greedy))
        } else {
            Some((lo, hi, greedy))
        }
    }

    // ----------------------------------------------------------------- atoms

    fn parse_backslash_atom(&mut self) -> Option<(Node, bool)> {
        let e = self.bump()?;
        let magic = self.magic;
        let (node, quantifiable) = match e {
            'n' => (Node::Char('\n'), true),
            't' => (Node::Char('\t'), true),
            'r' => (Node::Char('\r'), true),
            'e' => (Node::Char('\u{1b}'), true),
            'b' => (Node::Char('\u{8}'), true),
            'd' | 'D' | 'w' | 'W' | 's' | 'S' | 'x' | 'X' | 'o' | 'O' | 'h' | 'H' | 'p' | 'P'
            | 'a' | 'A' | 'l' | 'L' | 'u' | 'U' | 'f' | 'F' | 'i' | 'I' | 'k' | 'K' => {
                let item = class_from_letter(e).unwrap_or(ClassItem::Word);
                (Node::Class(Class::single(item)), true)
            }
            '(' => {
                if magic == Magic::All {
                    (Node::Char('('), true)
                } else {
                    (self.parse_group_node(true), true)
                }
            }
            '%' => {
                if magic == Magic::All {
                    (Node::Char('%'), true)
                } else {
                    (self.parse_percent_node(), true)
                }
            }
            '<' => {
                if magic == Magic::All {
                    (Node::Char('<'), true)
                } else {
                    (Node::WordStart, false)
                }
            }
            '>' => {
                if magic == Magic::All {
                    (Node::Char('>'), true)
                } else {
                    (Node::WordEnd, false)
                }
            }
            '_' => return self.parse_underscore_atom(),
            'z' => self.parse_z_form(),
            '1'..='9' => (Node::Backref(e.to_digit(10).unwrap_or(0) as usize), true),
            '.' => {
                if magic >= Magic::On {
                    (Node::Char('.'), true)
                } else {
                    (Node::Any { nl: false }, true)
                }
            }
            '[' => {
                if magic >= Magic::On {
                    (Node::Char('['), true)
                } else {
                    // Step back onto the '[' so the collection parser sees it.
                    self.pos -= 1;
                    (self.class_node(false), true)
                }
            }
            '^' => {
                if magic == Magic::None {
                    (Node::CaretAny, false)
                } else {
                    (Node::Char('^'), true)
                }
            }
            '$' => {
                if magic == Magic::None {
                    (Node::DollarAny, false)
                } else {
                    (Node::Char('$'), true)
                }
            }
            'c' | 'C' | 'v' | 'm' | 'M' | 'V' | 'Z' => (Node::Noop, false),
            other => (Node::Char(other), true),
        };
        Some((node, quantifiable))
    }

    fn parse_z_form(&mut self) -> (Node, bool) {
        match self.peek() {
            Some('s') => {
                self.bump();
                (Node::Zs, false)
            }
            Some('e') => {
                self.bump();
                (Node::Ze, false)
            }
            Some('(') => {
                self.bump();
                (self.parse_group_node(false), true)
            }
            Some(c) if c.is_ascii_digit() => {
                self.bump();
                (Node::Noop, false)
            }
            _ => (Node::Char('z'), true),
        }
    }

    fn parse_underscore_atom(&mut self) -> Option<(Node, bool)> {
        let c = self.peek()?;
        match c {
            '.' => {
                self.bump();
                Some((Node::Any { nl: true }, true))
            }
            '^' => {
                self.bump();
                Some((Node::CaretAny, false))
            }
            '$' => {
                self.bump();
                Some((Node::DollarAny, false))
            }
            '[' => Some((self.class_node(true), true)),
            '\\' if self.peek_at(1) == Some('[') => {
                self.pos += 1;
                Some((self.class_node(true), true))
            }
            _ => {
                let e = self.bump()?;
                match class_from_letter(e) {
                    Some(item) => Some((Node::Class(Class::single_nl(item)), true)),
                    None => Some((Node::Char(e), true)),
                }
            }
        }
    }

    fn parse_percent_node(&mut self) -> Node {
        let Some(kind) = self.bump() else {
            return Node::Char('%');
        };
        match kind {
            '(' => self.parse_group_node(false),
            'd' => Node::Char(self.take_radix(10, 10)),
            'o' => Node::Char(self.take_radix(8, 3)),
            'x' => Node::Char(self.take_radix(16, 2)),
            'u' => Node::Char(self.take_radix(16, 4)),
            'U' => Node::Char(self.take_radix(16, 8)),
            '^' => Node::StartText,
            '$' => Node::EndText,
            '#' => {
                if self.peek() == Some('=') {
                    self.bump();
                    if self.peek().is_some_and(|c| c.is_ascii_digit()) {
                        self.bump();
                    }
                }
                Node::Noop
            }
            'V' | 'v' | 'c' | 'l' | '\'' | 'C' => Node::Noop,
            '[' => Node::Noop,
            other => Node::Char(other),
        }
    }

    /// Read an integer in the given radix, at most max_digits digits, and turn
    /// it into a character.  A zero code point is vim's way of spelling a
    /// newline.
    fn take_radix(&mut self, radix: u32, max_digits: usize) -> char {
        let mut value: u32 = 0;
        let mut digits = 0usize;
        while digits < max_digits {
            let Some(d) = self.peek().and_then(|c| c.to_digit(radix)) else {
                break;
            };
            value = value.saturating_mul(radix).saturating_add(d);
            self.bump();
            digits += 1;
        }
        if digits == 0 {
            return '\u{fffd}';
        }
        let value = if value == 0 { 0x0a } else { value };
        char::from_u32(value).unwrap_or('\u{fffd}')
    }

    // ----------------------------------------------------------- collections

    /// Is there a closing ']' for the collection starting at start?  Vim
    /// treats an unterminated '[' as a literal character.
    fn class_terminated_at(&self, start: usize) -> bool {
        let mut i = start + 1;
        if self.chars.get(i).copied() == Some('^') {
            i += 1;
        }
        if self.chars.get(i).copied() == Some(']') {
            i += 1;
            if i >= self.chars.len() {
                // "[]" works like "[]]": a collection holding ']'.
                return true;
            }
        }
        while let Some(&c) = self.chars.get(i) {
            match c {
                '\\' => i += 2,
                ']' => return true,
                _ => i += 1,
            }
        }
        false
    }

    fn class_node(&mut self, with_nl: bool) -> Node {
        if !self.class_terminated_at(self.pos) {
            self.pos += 1;
            return Node::Char('[');
        }
        Node::Class(self.parse_class(with_nl))
    }

    fn try_posix(&mut self) -> Option<Vec<ClassItem>> {
        let start = self.pos;
        let mut i = start + 2;
        while self.chars.get(i).is_some_and(|c| c.is_ascii_lowercase()) {
            i += 1;
        }
        if self.chars.get(i).copied() != Some(':') || self.chars.get(i + 1).copied() != Some(']') {
            return None;
        }
        let name: String = self.chars[start + 2..i].iter().collect();
        let items = match name.as_str() {
            "alnum" => vec![ClassItem::Alpha, ClassItem::Digit],
            "alpha" => vec![ClassItem::Alpha],
            "blank" => vec![ClassItem::Blank],
            "cntrl" => vec![ClassItem::Cntrl],
            "digit" => vec![ClassItem::Digit],
            "graph" => vec![ClassItem::Graph],
            "lower" => vec![ClassItem::Lower],
            "print" => vec![ClassItem::Printable],
            "punct" => vec![ClassItem::Punct],
            "space" => vec![ClassItem::Space],
            "upper" => vec![ClassItem::Upper],
            "xdigit" => vec![ClassItem::Hex],
            "return" => vec![ClassItem::Char('\r')],
            "tab" => vec![ClassItem::Char('\t')],
            "escape" => vec![ClassItem::Char('\u{1b}')],
            "backspace" => vec![ClassItem::Char('\u{8}')],
            "ident" | "keyword" => vec![ClassItem::Word],
            "fname" => vec![ClassItem::FileName],
            _ => return None,
        };
        self.pos = i + 2;
        Some(items)
    }

    fn parse_class(&mut self, with_nl: bool) -> Class {
        self.bump();
        let mut negated = false;
        if self.peek() == Some('^') {
            negated = true;
            self.bump();
        }
        let mut items: Vec<ClassItem> = Vec::new();
        let mut last_char: Option<(usize, char)> = None;
        let mut first = true;
        while let Some(c) = self.peek() {
            if c == ']' && !first {
                self.bump();
                break;
            }
            if c == '[' && self.peek_at(1) == Some(':') {
                if let Some(mut posix) = self.try_posix() {
                    items.append(&mut posix);
                    last_char = None;
                    first = false;
                    continue;
                }
            }
            if c == '-' {
                if let Some((idx, lo)) = last_char {
                    if self.peek_at(1).is_some_and(|n| n != ']') {
                        self.bump();
                        if let Some(hi) = self.parse_class_char() {
                            if lo <= hi {
                                items[idx] = ClassItem::Range(lo, hi);
                            } else {
                                items[idx] = ClassItem::Char(lo);
                                items.push(ClassItem::Char('-'));
                                items.push(ClassItem::Char(hi));
                            }
                            last_char = None;
                            first = false;
                            continue;
                        }
                    }
                }
                self.bump();
                items.push(ClassItem::Char('-'));
                last_char = None;
                first = false;
                continue;
            }
            let idx = items.len();
            let (item, single) = if c == '\\' {
                self.bump();
                self.parse_class_escape()
            } else {
                self.bump();
                (ClassItem::Char(c), Some(c))
            };
            items.push(item);
            last_char = single.map(|ch| (idx, ch));
            first = false;
        }
        Class {
            items,
            negated,
            with_nl,
        }
    }

    fn parse_class_char(&mut self) -> Option<char> {
        let c = self.bump()?;
        if c != '\\' {
            return Some(c);
        }
        let e = self.bump()?;
        Some(match e {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            'e' => '\u{1b}',
            'b' => '\u{8}',
            'd' => self.take_radix(10, 10),
            'o' => self.take_radix(8, 3),
            'x' => self.take_radix(16, 2),
            'u' => self.take_radix(16, 4),
            'U' => self.take_radix(16, 8),
            other => other,
        })
    }

    fn parse_class_escape(&mut self) -> (ClassItem, Option<char>) {
        let Some(e) = self.bump() else {
            return (ClassItem::Char('\\'), None);
        };
        match e {
            'n' => (ClassItem::Char('\n'), Some('\n')),
            't' => (ClassItem::Char('\t'), Some('\t')),
            'r' => (ClassItem::Char('\r'), Some('\r')),
            'e' => (ClassItem::Char('\u{1b}'), Some('\u{1b}')),
            'b' => (ClassItem::Char('\u{8}'), Some('\u{8}')),
            'd' | 'o' | 'x' | 'u' | 'U' => {
                let (radix, max) = match e {
                    'd' => (10, 10),
                    'o' => (8, 3),
                    'x' => (16, 2),
                    'u' => (16, 4),
                    _ => (16, 8),
                };
                if self.peek().is_some_and(|c| c.is_digit(radix)) {
                    let ch = self.take_radix(radix, max);
                    (ClassItem::Char(ch), Some(ch))
                } else {
                    match class_from_letter(e) {
                        Some(item) => (item, None),
                        None => (ClassItem::Char(e), Some(e)),
                    }
                }
            }
            ']' | '^' | '-' | '\\' => (ClassItem::Char(e), Some(e)),
            _ => match class_from_letter(e) {
                Some(item) => (item, None),
                None => (ClassItem::Char(e), Some(e)),
            },
        }
    }
}

/// Parse a brace bound. `cap_as_limit` truncates a too-large maximum to
/// [`MAX_REPEAT`]; otherwise a too-large minimum becomes `MAX_REPEAT + 1`,
/// which the compiler rejects.
fn bound_from_digits(src: &str, cap_as_limit: bool) -> u32 {
    let above = if cap_as_limit {
        MAX_REPEAT
    } else {
        MAX_REPEAT + 1
    };
    match src.parse::<u64>() {
        Ok(n) if n > u64::from(MAX_REPEAT) => above,
        Ok(n) => u32::try_from(n).unwrap_or(above),
        Err(_) => above,
    }
}

fn repeat(node: Node, lo: u32, hi: u32, greedy: bool) -> Node {
    Node::Repeat {
        node: Box::new(node),
        lo,
        hi,
        greedy,
    }
}
// -------------------------------------------------------------------- compiler

struct Ctx {
    progs: Vec<Vec<Inst>>,
    aux_len: usize,
}

fn compile_alt(branches: &[Vec<Node>], prog: &mut Vec<Inst>, ctx: &mut Ctx) {
    if branches.len() <= 1 {
        if let Some(branch) = branches.first() {
            compile_seq(branch, prog, ctx);
        }
        return;
    }
    let mut jumps: Vec<usize> = Vec::new();
    let count = branches.len();
    for (i, branch) in branches.iter().enumerate() {
        if i + 1 < count {
            let split_at = prog.len();
            prog.push(Inst::Split(0, 0));
            let body_at = prog.len();
            compile_seq(branch, prog, ctx);
            let jump_at = prog.len();
            prog.push(Inst::Jmp(0));
            let next_at = prog.len();
            prog[split_at] = Inst::Split(body_at, next_at);
            jumps.push(jump_at);
        } else {
            compile_seq(branch, prog, ctx);
        }
    }
    let end = prog.len();
    for jump in jumps {
        prog[jump] = Inst::Jmp(end);
    }
}

fn compile_seq(nodes: &[Node], prog: &mut Vec<Inst>, ctx: &mut Ctx) {
    for node in nodes {
        compile_node(node, prog, ctx);
    }
}

fn compile_node(node: &Node, prog: &mut Vec<Inst>, ctx: &mut Ctx) {
    match node {
        Node::Char(c) => prog.push(Inst::Char(*c)),
        Node::Any { nl } => prog.push(if *nl { Inst::AnyNl } else { Inst::Any }),
        Node::Class(class) => prog.push(Inst::Class(class.clone())),
        Node::Caret => prog.push(Inst::StartLine),
        Node::Dollar => prog.push(Inst::EndLine),
        Node::CaretAny => prog.push(Inst::StartLineAny),
        Node::DollarAny => prog.push(Inst::EndLineAny),
        Node::StartText => prog.push(Inst::StartText),
        Node::EndText => prog.push(Inst::EndText),
        Node::WordStart => prog.push(Inst::WordStart),
        Node::WordEnd => prog.push(Inst::WordEnd),
        Node::Zs => prog.push(Inst::Zs),
        Node::Ze => prog.push(Inst::Ze),
        Node::Noop => {}
        Node::Backref(number) => prog.push(Inst::Backref(number.saturating_sub(1))),
        Node::Group { cap, branches } => {
            if let Some(idx) = cap {
                prog.push(Inst::Save(idx * 2));
            }
            compile_alt(branches, prog, ctx);
            if let Some(idx) = cap {
                prog.push(Inst::Save(idx * 2 + 1));
            }
        }
        Node::Look { positive, node } => {
            let mut sub = Vec::new();
            compile_node(node, &mut sub, ctx);
            sub.push(Inst::Accept);
            let idx = ctx.progs.len();
            ctx.progs.push(sub);
            prog.push(Inst::Look {
                positive: *positive,
                prog: idx,
            });
        }
        Node::Repeat {
            node,
            lo,
            hi,
            greedy,
        } => compile_repeat(node, *lo, *hi, *greedy, prog, ctx),
    }
}

fn compile_repeat(
    node: &Node,
    lo: u32,
    hi: u32,
    greedy: bool,
    prog: &mut Vec<Inst>,
    ctx: &mut Ctx,
) {
    // A minimum the engine refuses to run cannot match anything. Capping it
    // and matching a shorter text would accept strings the pattern rejects.
    if lo > MAX_REPEAT {
        prog.push(Inst::Fail);
        return;
    }
    let hi_limit = if hi == u32::MAX {
        None
    } else {
        let capped = hi.min(MAX_REPEAT);
        if lo > capped {
            prog.push(Inst::Fail);
            return;
        }
        Some(capped)
    };

    let count = ctx.aux_len;
    ctx.aux_len += 1;
    // Unbounded repeats of a body that can match empty need a progress
    // guard. A finite maximum already bounds the loop.
    let guard = if hi_limit.is_none() && nullable(node) {
        let slot = ctx.aux_len;
        ctx.aux_len += 1;
        Some(slot)
    } else {
        None
    };

    prog.push(Inst::Reset(count));
    let loop_at = prog.len();

    let hi_at = hi_limit.map(|limit| {
        let at = prog.len();
        prog.push(Inst::IfLt {
            slot: count,
            limit,
            then_pc: 0,
            else_pc: 0,
        });
        (at, limit)
    });

    let lo_at = prog.len();
    prog.push(Inst::IfLt {
        slot: count,
        limit: lo,
        then_pc: 0,
        else_pc: 0,
    });
    let split_at = prog.len();
    prog.push(Inst::Split(0, 0));
    let body_at = prog.len();
    if let Some(slot) = guard {
        prog.push(Inst::Mark(slot));
    }
    compile_node(node, prog, ctx);

    let after = if let Some(slot) = guard {
        // Progress jumps to the advancing path when the body consumed input.
        // An empty iteration still counts, but once the minimum is met it
        // leaves the loop so a nullable body cannot spin.
        let progress_at = prog.len();
        prog.push(Inst::Progress { slot, back: 0 });
        prog.push(Inst::Inc(count));
        let stall_at = prog.len();
        prog.push(Inst::IfLt {
            slot: count,
            limit: lo,
            then_pc: loop_at,
            else_pc: 0,
        });
        let advanced = prog.len();
        prog[progress_at] = Inst::Progress {
            slot,
            back: advanced,
        };
        prog.push(Inst::Inc(count));
        prog.push(Inst::Jmp(loop_at));
        let after = prog.len();
        prog[stall_at] = Inst::IfLt {
            slot: count,
            limit: lo,
            then_pc: loop_at,
            else_pc: after,
        };
        after
    } else {
        prog.push(Inst::Inc(count));
        prog.push(Inst::Jmp(loop_at));
        prog.len()
    };

    if let Some((at, limit)) = hi_at {
        prog[at] = Inst::IfLt {
            slot: count,
            limit,
            then_pc: at + 1,
            else_pc: after,
        };
    }
    prog[lo_at] = Inst::IfLt {
        slot: count,
        limit: lo,
        then_pc: body_at,
        else_pc: split_at,
    };
    prog[split_at] = if greedy {
        Inst::Split(body_at, after)
    } else {
        Inst::Split(after, body_at)
    };
}

fn nullable(node: &Node) -> bool {
    match node {
        Node::Char(_) | Node::Any { .. } | Node::Class(_) => false,
        Node::Backref(_) | Node::Look { .. } | Node::Noop => true,
        Node::Caret
        | Node::Dollar
        | Node::CaretAny
        | Node::DollarAny
        | Node::StartText
        | Node::EndText
        | Node::WordStart
        | Node::WordEnd
        | Node::Zs
        | Node::Ze => true,
        Node::Group { branches, .. } => branches.iter().any(|b| b.iter().all(nullable)),
        Node::Repeat { node, lo, .. } => *lo == 0 || nullable(node),
    }
}

// --------------------------------------------------------------------- matcher

struct Regex {
    prog: Vec<Inst>,
    progs: Vec<Vec<Inst>>,
    ngroups: usize,
    aux_len: usize,
    ci: bool,
}

#[derive(Clone)]
struct State {
    pos: usize,
    caps: Vec<Option<usize>>,
    zs: usize,
    ze: Option<usize>,
    aux: Vec<usize>,
}

struct Matcher<'a> {
    text: &'a [char],
    progs: &'a [Vec<Inst>],
    ci: bool,
    multiline: bool,
    budget: Cell<u64>,
    /// Set when the backtracking stack would pass [`MAX_STACK_BYTES`].
    /// The rest of the search stops instead of continuing without a branch.
    give_up: Cell<bool>,
}

/// Bytes one saved alternative occupies: the program counter, the state
/// header, and the capture and aux elements stored on the heap.
fn stacked_frame_bytes(caps_len: usize, aux_len: usize) -> usize {
    std::mem::size_of::<usize>()
        + std::mem::size_of::<State>()
        + caps_len * std::mem::size_of::<Option<usize>>()
        + aux_len * std::mem::size_of::<usize>()
}

fn frame_bytes(st: &State) -> usize {
    stacked_frame_bytes(st.caps.len(), st.aux.len())
}

impl Matcher<'_> {
    fn char_eq(&self, a: char, b: char) -> bool {
        if a == b {
            return true;
        }
        if !self.ci {
            return false;
        }
        if a.is_ascii() && b.is_ascii() {
            return a.eq_ignore_ascii_case(&b);
        }
        a.to_lowercase().eq(b.to_lowercase())
    }

    /// True when `start` can begin a match, based on the first instruction.
    /// Only instructions that must consume a character are filtered; anchors
    /// and counted repeats fall through to the full matcher.
    fn start_can_match(&self, first: Option<&Inst>, start: usize) -> bool {
        match first {
            Some(Inst::Char(c)) => start < self.text.len() && self.char_eq(self.text[start], *c),
            Some(Inst::Any) => start < self.text.len() && self.text[start] != '\n',
            Some(Inst::AnyNl) => start < self.text.len(),
            Some(Inst::Class(class)) => {
                start < self.text.len() && self.class_hit(class, self.text[start])
            }
            _ => true,
        }
    }

    fn class_hit(&self, class: &Class, c: char) -> bool {
        let mut positive = class_items_match(&class.items, c);
        if self.ci && !positive {
            for other in c.to_lowercase().chain(c.to_uppercase()) {
                if other != c && class_items_match(&class.items, other) {
                    positive = true;
                    break;
                }
            }
        }
        if c == '\n' {
            if class.negated {
                return !positive;
            }
            return positive || class.with_nl;
        }
        positive != class.negated
    }

    fn exec(&self, prog: &[Inst], mut st: State) -> Option<State> {
        let mut stack: Vec<(usize, State)> = Vec::new();
        let mut stack_bytes = 0usize;
        let mut pc = 0usize;
        loop {
            if self.give_up.get() {
                return None;
            }
            let budget = self.budget.get();
            if budget == 0 {
                return None;
            }
            self.budget.set(budget - 1);
            if pc >= prog.len() {
                match stack.pop() {
                    Some((p, s)) => {
                        pc = p;
                        st = s;
                        continue;
                    }
                    None => return None,
                }
            }
            let mut next = pc + 1;
            let mut failed = false;
            match &prog[pc] {
                Inst::Char(c) => {
                    if st.pos < self.text.len() && self.char_eq(self.text[st.pos], *c) {
                        st.pos += 1;
                    } else {
                        failed = true;
                    }
                }
                Inst::Any => {
                    if st.pos < self.text.len() && self.text[st.pos] != '\n' {
                        st.pos += 1;
                    } else {
                        failed = true;
                    }
                }
                Inst::AnyNl => {
                    if st.pos < self.text.len() {
                        st.pos += 1;
                    } else {
                        failed = true;
                    }
                }
                Inst::Class(class) => {
                    if st.pos < self.text.len() && self.class_hit(class, self.text[st.pos]) {
                        st.pos += 1;
                    } else {
                        failed = true;
                    }
                }
                Inst::StartLine => {
                    let ok = if self.multiline {
                        st.pos == 0 || self.text[st.pos - 1] == '\n'
                    } else {
                        st.pos == 0
                    };
                    failed = !ok;
                }
                Inst::EndLine => {
                    let ok = if self.multiline {
                        st.pos == self.text.len() || self.text[st.pos] == '\n'
                    } else {
                        st.pos == self.text.len()
                    };
                    failed = !ok;
                }
                Inst::StartLineAny => {
                    failed = !(st.pos == 0 || self.text[st.pos - 1] == '\n');
                }
                Inst::EndLineAny => {
                    failed = !(st.pos == self.text.len() || self.text[st.pos] == '\n');
                }
                Inst::StartText => failed = st.pos != 0,
                Inst::EndText => failed = st.pos != self.text.len(),
                Inst::WordStart => {
                    let before_ok = st.pos == 0 || !is_word_char(self.text[st.pos - 1]);
                    let after_ok = st.pos < self.text.len() && is_word_char(self.text[st.pos]);
                    failed = !(before_ok && after_ok);
                }
                Inst::WordEnd => {
                    let before_ok = st.pos > 0 && is_word_char(self.text[st.pos - 1]);
                    let after_ok = st.pos >= self.text.len() || !is_word_char(self.text[st.pos]);
                    failed = !(before_ok && after_ok);
                }
                Inst::Save(slot) => match st.caps.get_mut(*slot) {
                    Some(cell) => *cell = Some(st.pos),
                    None => failed = true,
                },
                Inst::Zs => st.zs = st.pos,
                Inst::Ze => st.ze = Some(st.pos),
                Inst::Split(a, b) => {
                    // Keep the alternative. Dropping it would hide the choice
                    // a long `a*` needs in order to give a character back.
                    // If saving it would pass the byte budget, fail the whole
                    // search instead of continuing with a hole in the stack.
                    let bytes = frame_bytes(&st);
                    if stack_bytes.saturating_add(bytes) > MAX_STACK_BYTES {
                        self.give_up.set(true);
                        return None;
                    }
                    stack_bytes += bytes;
                    stack.push((*b, st.clone()));
                    next = *a;
                }
                Inst::Jmp(target) => next = *target,
                Inst::Backref(idx) => {
                    let open = st.caps.get(idx * 2).copied().flatten();
                    let close = st.caps.get(idx * 2 + 1).copied().flatten();
                    // Vim matches a back-reference to a group that did not
                    // participate as the empty string (checked against the
                    // backtracking and the NFA engines of Vim 9.9).
                    if let (Some(from), Some(to)) = (open, close) {
                        if to < from {
                            failed = true;
                        } else {
                            let len = to - from;
                            let same = match (
                                self.text.get(from..to),
                                self.text.get(st.pos..st.pos.saturating_add(len)),
                            ) {
                                (Some(source), Some(target)) if target.len() == len => source
                                    .iter()
                                    .zip(target.iter())
                                    .all(|(a, b)| self.char_eq(*a, *b)),
                                _ => false,
                            };
                            if same {
                                st.pos += len;
                            } else {
                                failed = true;
                            }
                        }
                    }
                }
                Inst::Look {
                    positive,
                    prog: sub,
                } => match self.progs.get(*sub) {
                    None => failed = true,
                    Some(subprog) => {
                        let sub_state = State {
                            pos: st.pos,
                            caps: st.caps.clone(),
                            zs: st.zs,
                            ze: st.ze,
                            aux: st.aux.clone(),
                        };
                        let hit = self.exec(subprog, sub_state);
                        if *positive {
                            match hit {
                                Some(sub_state) => st.caps = sub_state.caps,
                                None => failed = true,
                            }
                        } else if hit.is_some() {
                            failed = true;
                        }
                    }
                },
                Inst::Mark(slot) => match st.aux.get_mut(*slot) {
                    Some(cell) => *cell = st.pos,
                    None => failed = true,
                },
                Inst::Progress { slot, back } => match st.aux.get(*slot) {
                    Some(marked) if *marked != st.pos => next = *back,
                    Some(_) => {}
                    None => failed = true,
                },
                Inst::Reset(slot) => match st.aux.get_mut(*slot) {
                    Some(cell) => *cell = 0,
                    None => failed = true,
                },
                Inst::Inc(slot) => match st.aux.get_mut(*slot) {
                    Some(cell) => *cell = cell.saturating_add(1),
                    None => failed = true,
                },
                Inst::IfLt {
                    slot,
                    limit,
                    then_pc,
                    else_pc,
                } => match st.aux.get(*slot) {
                    Some(value) => {
                        next = if *value < *limit as usize {
                            *then_pc
                        } else {
                            *else_pc
                        };
                    }
                    None => failed = true,
                },
                Inst::Fail => failed = true,
                Inst::Accept => return Some(st),
            }
            if failed {
                match stack.pop() {
                    Some((p, s)) => {
                        stack_bytes = stack_bytes.saturating_sub(frame_bytes(&s));
                        pc = p;
                        st = s;
                    }
                    None => return None,
                }
            } else {
                pc = next;
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    static COMPILE_COUNT: Cell<u64> = const { Cell::new(0) };
}

fn compile_pattern(pattern: &str, ignore_case: bool) -> Regex {
    #[cfg(test)]
    COMPILE_COUNT.with(|count| count.set(count.get() + 1));
    let mut parser = Parser::new(pattern);
    let branches = parser.parse_alt();
    let mut ctx = Ctx {
        progs: Vec::new(),
        aux_len: 0,
    };
    let mut prog = Vec::new();
    compile_alt(&branches, &mut prog, &mut ctx);
    prog.push(Inst::Accept);
    Regex {
        prog,
        progs: ctx.progs,
        ngroups: parser.ngroups,
        aux_len: ctx.aux_len,
        // Vim's \c wins over \C regardless of their order in the pattern.
        ci: if parser.saw_icase {
            true
        } else if parser.saw_noicase {
            false
        } else {
            ignore_case
        },
    }
}

/// Mandatory characters at the front of a program. A split, anchor, or
/// repeat ends the run: those can match without consuming this text.
fn leading_literals(prog: &[Inst]) -> Vec<char> {
    let mut out = Vec::new();
    for inst in prog {
        match inst {
            Inst::Char(c) => out.push(*c),
            _ => break,
        }
    }
    out
}

fn byte_at(offsets: &[usize], char_idx: usize, fallback: usize) -> usize {
    offsets.get(char_idx).copied().unwrap_or(fallback)
}

fn search(re: &Regex, text: &str, from_byte: usize, multiline: bool) -> Option<Match> {
    let chars: Vec<char> = text.chars().collect();
    let mut offsets: Vec<usize> = Vec::with_capacity(chars.len() + 1);
    let mut byte = 0usize;
    for ch in &chars {
        offsets.push(byte);
        byte += ch.len_utf8();
    }
    offsets.push(byte);
    let from_char = offsets
        .partition_point(|&off| off < from_byte)
        .min(chars.len());
    let budget = START_BUDGET
        .saturating_add(BUDGET_PER_CHAR.saturating_mul(chars.len() as u64))
        .min(MAX_BUDGET);
    let matcher = Matcher {
        text: &chars,
        progs: &re.progs,
        ci: re.ci,
        multiline,
        budget: Cell::new(budget),
        give_up: Cell::new(false),
    };
    let first = re.prog.first();
    let prefix = leading_literals(&re.prog);
    let text_end = offsets.last().copied().unwrap_or(0);
    for start in from_char..=chars.len() {
        if matcher.give_up.get() || matcher.budget.get() == 0 {
            return None;
        }
        if !prefix.is_empty() {
            let end = start + prefix.len();
            let Some(window) = chars.get(start..end) else {
                continue;
            };
            if !window
                .iter()
                .zip(&prefix)
                .all(|(got, want)| matcher.char_eq(*got, *want))
            {
                continue;
            }
        } else if !matcher.start_can_match(first, start) {
            continue;
        }
        let state = State {
            pos: start,
            caps: vec![None; re.ngroups * 2],
            zs: start,
            ze: None,
            aux: if re.aux_len == 0 {
                Vec::new()
            } else {
                vec![0; re.aux_len]
            },
        };
        if let Some(end_state) = matcher.exec(&re.prog, state) {
            let start_char = end_state.zs.min(chars.len());
            let end_char = end_state
                .ze
                .unwrap_or(end_state.pos)
                .max(start_char)
                .min(chars.len());
            let mut groups = Vec::with_capacity(re.ngroups);
            for pair in end_state.caps.chunks_exact(2) {
                let open = pair.first().copied().flatten();
                let close = pair.get(1).copied().flatten();
                groups.push(match (open, close) {
                    (Some(a), Some(b)) if b >= a => Some((
                        byte_at(&offsets, a, text_end),
                        byte_at(&offsets, b, text_end),
                    )),
                    _ => None,
                });
            }
            return Some(Match {
                start: byte_at(&offsets, start_char, text_end),
                end: byte_at(&offsets, end_char, text_end),
                groups,
            });
        }
    }
    None
}

struct CacheEntry {
    pattern: String,
    ignore_case: bool,
    re: Arc<Regex>,
}

thread_local! {
    static COMPILED: RefCell<Vec<CacheEntry>> = const { RefCell::new(Vec::new()) };
}

fn compile_cached(pattern: &str, ignore_case: bool) -> Arc<Regex> {
    if pattern.len() <= CACHE_MAX_PATTERN {
        let hit = COMPILED.with(|slot| {
            let mut cache = slot.borrow_mut();
            let found = cache
                .iter()
                .position(|entry| entry.ignore_case == ignore_case && entry.pattern == pattern);
            found.map(|index| {
                let entry = cache.remove(index);
                let re = Arc::clone(&entry.re);
                cache.push(entry);
                re
            })
        });
        if let Some(re) = hit {
            return re;
        }
    }
    let re = Arc::new(compile_pattern(pattern, ignore_case));
    if pattern.len() <= CACHE_MAX_PATTERN {
        COMPILED.with(|slot| {
            let mut cache = slot.borrow_mut();
            if cache.len() >= CACHE_CAP {
                cache.remove(0);
            }
            cache.push(CacheEntry {
                pattern: pattern.to_string(),
                ignore_case,
                re: Arc::clone(&re),
            });
        });
    }
    re
}

/// The text and byte ranges (whole match first, then groups) of the match
/// currently being replaced by `:s\=`.
type LastMatch = Option<(String, Vec<Option<(usize, usize)>>)>;

thread_local! {
    /// The match `submatch()` sees while a `:s\=` replacement is evaluated.
    static LAST_MATCH: std::cell::RefCell<LastMatch> = const { std::cell::RefCell::new(None) };
}

/// Remember the current match for `submatch()` (called by the `:`s\=` layer).
pub fn set_last_match(text: &str, groups: &[Option<(usize, usize)>]) {
    LAST_MATCH.with(|slot| {
        *slot.borrow_mut() = Some((text.to_string(), groups.to_vec()));
    });
}

/// Forget the remembered match.
pub fn clear_last_match() {
    LAST_MATCH.with(|slot| *slot.borrow_mut() = None);
}

/// `submatch({nr})`: the text of capture group {nr} of the last match.
pub fn submatch(nr: usize) -> String {
    LAST_MATCH.with(|slot| {
        let guard = slot.borrow();
        let Some((text, groups)) = guard.as_ref() else {
            return String::new();
        };
        // groups[0] is the whole match, groups[n] is capture group n.
        groups
            .get(nr)
            .and_then(|group| *group)
            .and_then(|(start, end)| text.get(start..end))
            .unwrap_or("")
            .to_string()
    })
}

/// A single regular-expression match.
///
/// start / end are byte offsets into the searched text; end is exclusive.
/// groups[i] is capture group i + 1 (byte offsets), or None when that group
/// did not participate in the match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    pub start: usize,
    pub end: usize,
    pub groups: Vec<Option<(usize, usize)>>,
}

/// Find the first match and its capture groups.
/// True when `pattern` uses a look-behind assertion the engine cannot honour.
///
/// Ex commands that mutate text or move the cursor check this first and report
/// `E870` instead of quietly acting on a pattern that means something else.
/// The scan understands the `\v` (very magic) prefix; the mid-pattern magic
/// switches (`\m`, `\M`, `\V`) are not modelled, which can only cause a false
/// negative, never a false positive on ordinary patterns.
pub fn has_unsupported_lookbehind(pattern: &str) -> bool {
    let very_magic = pattern.starts_with("\\v");
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = usize::from(very_magic) * 2;
    while i < chars.len() {
        if very_magic {
            if chars[i] == '@'
                && chars.get(i + 1) == Some(&'<')
                && matches!(chars.get(i + 2), Some('=') | Some('!'))
            {
                return true;
            }
        } else if chars[i] == '\\' {
            if chars.get(i + 1) == Some(&'@')
                && chars.get(i + 2) == Some(&'<')
                && matches!(chars.get(i + 3), Some('=') | Some('!'))
            {
                return true;
            }
            // Skip the escaped character so `\\@<=` (a literal backslash) is
            // not mistaken for the operator.
            i += 1;
        }
        i += 1;
    }
    false
}

pub fn find_captures(pattern: &str, text: &str, ignore_case: bool) -> Option<Match> {
    let re = compile_cached(pattern, ignore_case);
    search(&re, text, 0, false)
}

/// Find the first match in multiline mode: '^' and '$' bind to line starts and
/// line ends, and the '\_' atoms may cross line breaks.
pub fn find_multiline(pattern: &str, text: &str, ignore_case: bool) -> Option<Match> {
    let re = compile_cached(pattern, ignore_case);
    search(&re, text, 0, true)
}

/// Find the first match at or after byte offset from.
pub fn find_from(pattern: &str, text: &str, from: usize, ignore_case: bool) -> Option<Match> {
    let re = compile_cached(pattern, ignore_case);
    search(&re, text, from.min(text.len()), false)
}

/// Find the first match; returns (start, end) in byte offsets.
pub fn find(pattern: &str, text: &str, ignore_case: bool) -> Option<(usize, usize)> {
    find_captures(pattern, text, ignore_case).map(|m| (m.start, m.end))
}

/// Boolean match for '=~' / '!~'.
pub fn is_match(pattern: &str, text: &str, ignore_case: bool) -> bool {
    find_captures(pattern, text, ignore_case).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_and_anchors() {
        assert!(is_match("evim", "evim", false));
        assert!(!is_match("evim", "vim", false));
        assert!(is_match("^git", "gitcommit", false));
        assert!(!is_match("^git", "nogitcommit", false));
        assert!(is_match("commit$", "gitcommit", false));
        assert!(!is_match("commit$", "gitcommitx", false));
        assert!(is_match("xterm", "xterm-256color", false));
    }

    #[test]
    fn dot_star_and_classes() {
        assert!(is_match("a.c", "abc", false));
        assert!(is_match("ab*c", "ac", false));
        assert!(is_match("ab*c", "abbbc", false));
        assert!(is_match("[0-9]\\+", "file7", false));
        assert!(!is_match("[0-9]\\+", "file", false));
        assert!(is_match("\\d\\+", "v2", false));
        assert!(is_match("\\S\\+", "abc", false));
        assert!(is_match("[^a]", "b", false));
        assert!(!is_match("[^a]", "a", false));
    }

    #[test]
    fn groups_and_alternation() {
        assert!(is_match("\\%(a\\|b\\)c", "bc", false));
        assert!(is_match("\\(foo\\|bar\\)", "xxbarxx", false));
        assert!(!is_match("\\(foo\\|bar\\)", "xxbazxx", false));
        assert!(is_match("a\\{2,3\\}", "aaa", false));
        assert!(!is_match("a\\{2,3\\}", "a", false));
        assert!(is_match("a\\+", "aaa", false));
        assert!(is_match("ab\\=c", "ac", false));
    }

    #[test]
    fn case_awareness() {
        assert!(!is_match("Evim", "evim", false));
        assert!(is_match("Evim", "evim", true));
        assert!(is_match("\\cEVIM", "evim", false));
        // Character classes with case folding.
        assert!(!is_match("B", "a", false));
    }

    #[test]
    fn find_returns_byte_offsets() {
        assert_eq!(find("b", "abc", false), Some((1, 2)));
        assert_eq!(find("z", "abc", false), None);
        assert_eq!(find("^", "abc", false), Some((0, 0)));
        assert_eq!(find("", "abc", false), Some((0, 0)));
    }

    #[test]
    fn captures_and_markers_are_available_internally() {
        let hit = find_captures("\\(a\\)b", "xab", false).unwrap();
        assert_eq!((hit.start, hit.end), (1, 3));
        assert_eq!(hit.groups, vec![Some((1, 2))]);
    }

    #[test]
    fn an_overflowing_repeat_does_not_match_the_empty_string() {
        assert_eq!(find(r"a\{99999999999\}", "a", false), None);
        assert_eq!(find(r"a\{99999999999\}", "", false), None);
        assert_eq!(find(r"a\{999999999999999999999\}", "aaaa", false), None);
        assert!(matches!(
            compile_pattern(r"a\{99999999999\}", false).prog.first(),
            Some(Inst::Fail)
        ));
        // A minimum the engine cannot run is unsatisfiable, not shortened.
        let text = "a".repeat(1000);
        assert_eq!(find(r"a\{1001\}", &text, false), None);
        assert_eq!(find(r"a\{1000\}", &text, false), Some((0, 1000)));
        assert_eq!(find(r"a\{1000\}", &"a".repeat(999), false), None);
        // A finite maximum above the cap stops at the cap.
        let longer = "a".repeat(1001);
        assert_eq!(find(r"a\{0,5000\}", &longer, false), Some((0, 1000)));
        // Unbounded stars are not subject to the cap.
        let stars = "a".repeat(1500);
        assert_eq!(find("a*", &stars, false), Some((0, 1500)));
    }

    #[test]
    fn nested_repeats_stay_a_counted_loop() {
        let prog = compile_pattern(r"\(a\{80\}\)\{80\}", false);
        assert!(
            prog.prog.len() < 64,
            "nested repeat unrolled into {} instructions",
            prog.prog.len()
        );
        assert!(compile_pattern(r"a\{1000\}", false).prog.len() < 32);
        // Unrolling would emit one Char per repetition. A counted loop
        // emits the body once.
        let chars = prog
            .prog
            .iter()
            .filter(|inst| matches!(inst, Inst::Char('a')))
            .count();
        assert_eq!(chars, 1, "body was copied {chars} times");
        assert!(prog.prog.iter().any(|inst| matches!(inst, Inst::Reset(_))));
        assert!(
            prog.prog
                .iter()
                .any(|inst| matches!(inst, Inst::IfLt { .. }))
        );
        let text = "a".repeat(80 * 80);
        assert_eq!(
            find(r"\(a\{80\}\)\{80\}", &text, false),
            Some((0, text.len()))
        );
        assert_eq!(find(r"\(a\{80\}\)\{80\}", &"a".repeat(6399), false), None);
        // Three levels still match exactly, and the program stays tiny.
        let deep = compile_pattern(r"\(\(a\{10\}\)\{10\}\)\{10\}", false);
        assert!(
            deep.prog.len() < 80,
            "deep repeat grew to {}",
            deep.prog.len()
        );
        let thousand = "a".repeat(1000);
        assert_eq!(
            find(r"\(\(a\{10\}\)\{10\}\)\{10\}", &thousand, false),
            Some((0, 1000))
        );
    }

    #[test]
    fn explosive_repeats_stop_on_the_step_budget() {
        // Correct answer is "no match"; the budget must return that without
        // exploring the whole exponential tree.
        let text = "a".repeat(30);
        assert_eq!(find(r"\(a\+\)\+b", &text, false), None);
        assert_eq!(find(r"\(a*\)*b", &text, false), None);
    }

    #[test]
    fn backreferences_do_not_panic_on_a_missing_group() {
        // No group was opened: the backref matches empty, like a group that
        // did not participate.
        assert_eq!(find(r"\1", "abc", false), Some((0, 0)));
        assert_eq!(find(r"\(a\)\?b\1", "b", false), Some((0, 1)));
        assert_eq!(find(r"\(a\)\?b\1", "aba", false), Some((0, 3)));
    }

    #[test]
    fn a_literal_prefix_skips_impossible_starts() {
        let mut text = "a".repeat(20_000);
        text.push_str("needle");
        assert_eq!(find("needle", &text, false), Some((20_000, 20_006)));
        assert_eq!(find("needle", &"a".repeat(20_000), false), None);
        // The skip is in characters, then reported in bytes.
        assert_eq!(find("你", "aa你", false), Some((2, 5)));
        assert_eq!(find(r"\cNaN", "nan", false), Some((0, 3)));
        // Case is part of the cache key.
        assert_eq!(find("A", "a", false), None);
        assert_eq!(find("A", "a", true), Some((0, 1)));
        assert_eq!(find("A", "a", false), None);
    }

    #[test]
    fn groups_past_the_capture_cap_still_match() {
        let pattern = r"\(a\)".repeat(70);
        let text = "a".repeat(70);
        let hit = find_captures(&pattern, &text, false).unwrap();
        assert_eq!((hit.start, hit.end), (0, 70));
        assert_eq!(hit.groups.len(), MAX_GROUPS);
        assert_eq!(hit.groups[0], Some((0, 1)));
        assert_eq!(hit.groups[MAX_GROUPS - 1], Some((63, 64)));
    }

    #[test]
    fn a_reversed_nongreedy_range_is_swapped() {
        assert_eq!(find(r"a\{-5,2\}", "aaaa", false), Some((0, 2)));
        assert_eq!(find(r"a\{4,2\}", "aaaa", false), Some((0, 4)));
    }

    fn exec_at(
        prog: &[Inst],
        progs: &[Vec<Inst>],
        text: &str,
        caps: Vec<Option<usize>>,
    ) -> Option<usize> {
        let chars: Vec<char> = text.chars().collect();
        let matcher = Matcher {
            text: &chars,
            progs,
            ci: false,
            multiline: false,
            budget: Cell::new(10_000),
            give_up: Cell::new(false),
        };
        let state = State {
            pos: 0,
            caps,
            zs: 0,
            ze: None,
            aux: Vec::new(),
        };
        matcher.exec(prog, state).map(|state| state.pos)
    }

    #[test]
    fn a_reversed_backreference_fails_instead_of_underflowing() {
        let prog = [Inst::Backref(0), Inst::Accept];
        // close < open used to compute `to - from` and panic.
        assert_eq!(exec_at(&prog, &[], "abcd", vec![Some(3), Some(1)]), None);
        // Endpoints outside the text fail closed.
        assert_eq!(exec_at(&prog, &[], "ab", vec![Some(0), Some(100)]), None);
        // A capture in order still matches that slice.
        assert_eq!(exec_at(&prog, &[], "abcd", vec![Some(0), Some(2)]), Some(2));
        // An empty capture (close == open) matches empty and does not panic.
        assert_eq!(exec_at(&prog, &[], "abcd", vec![Some(1), Some(1)]), Some(0));
    }

    #[test]
    fn a_bad_program_counter_or_lookaround_fails_closed() {
        assert_eq!(
            exec_at(&[Inst::Jmp(50), Inst::Accept], &[], "abc", Vec::new()),
            None
        );
        assert_eq!(
            exec_at(
                &[
                    Inst::Look {
                        positive: true,
                        prog: 3,
                    },
                    Inst::Accept,
                ],
                &[],
                "abc",
                Vec::new(),
            ),
            None
        );
        // A save or counter slot past the state vector must not panic.
        assert_eq!(
            exec_at(&[Inst::Save(4), Inst::Accept], &[], "a", Vec::new()),
            None
        );
        assert_eq!(
            exec_at(&[Inst::Inc(0), Inst::Accept], &[], "a", Vec::new()),
            None
        );
        assert_eq!(exec_at(&[Inst::Accept], &[], "abc", Vec::new()), Some(0));
    }

    #[test]
    fn the_step_budget_aborts_before_an_explosive_search_finishes() {
        let re = compile_pattern("abcdef", false);
        let chars: Vec<char> = "abcdef".chars().collect();
        let state = || State {
            pos: 0,
            caps: Vec::new(),
            zs: 0,
            ze: None,
            aux: Vec::new(),
        };
        let starved = Matcher {
            text: &chars,
            progs: &re.progs,
            ci: false,
            multiline: false,
            budget: Cell::new(1),
            give_up: Cell::new(false),
        };
        assert!(starved.exec(&re.prog, state()).is_none());
        let funded = Matcher {
            text: &chars,
            progs: &re.progs,
            ci: false,
            multiline: false,
            budget: Cell::new(100),
            give_up: Cell::new(false),
        };
        assert!(funded.exec(&re.prog, state()).is_some());

        let started = std::time::Instant::now();
        assert_eq!(find(r"\(a\+\)\+b", &"a".repeat(40), false), None);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        let text = format!("{}b", "a".repeat(40));
        assert_eq!(find(r"a\+b", &text, false), Some((0, text.len())));
    }

    #[test]
    fn the_compile_cache_reuses_a_pattern_and_keeps_case_apart() {
        COMPILED.with(|slot| slot.borrow_mut().clear());
        COMPILE_COUNT.with(|count| count.set(0));
        let pattern = "cache-proof-xyzzy";
        let end = 2 + pattern.len();
        assert_eq!(find(pattern, "xxcache-proof-xyzzy", false), Some((2, end)));
        let once = COMPILE_COUNT.with(|count| count.get());
        assert_eq!(once, 1);
        assert_eq!(find(pattern, "xxcache-proof-xyzzy", false), Some((2, end)));
        assert_eq!(COMPILE_COUNT.with(|count| count.get()), once);
        // ignore_case is part of the key, so this is a second compilation.
        assert_eq!(find(pattern, "xxcache-proof-xyzzy", true), Some((2, end)));
        assert_eq!(COMPILE_COUNT.with(|count| count.get()), once + 1);
        // A pattern past the cache limit is compiled on every search.
        let huge = "z".repeat(CACHE_MAX_PATTERN + 1);
        let before = COMPILE_COUNT.with(|count| count.get());
        assert_eq!(find(&huge, "y", false), None);
        assert_eq!(find(&huge, "y", false), None);
        assert_eq!(COMPILE_COUNT.with(|count| count.get()), before + 2);
    }

    #[test]
    fn the_compile_cache_drops_the_oldest_pattern() {
        COMPILED.with(|slot| slot.borrow_mut().clear());
        let patterns: Vec<String> = (0..CACHE_CAP).map(|n| format!("slot{n}token")).collect();
        for pattern in &patterns {
            assert_eq!(find(pattern, pattern, false), Some((0, pattern.len())));
        }
        COMPILE_COUNT.with(|count| count.set(0));
        // Repeating the newest entry is a hit, so nothing is compiled.
        let newest = patterns.last().expect("cache cap is non-zero");
        assert_eq!(find(newest, newest, false), Some((0, newest.len())));
        assert_eq!(COMPILE_COUNT.with(|count| count.get()), 0);
        // One more pattern evicts the oldest. Searching that one compiles again.
        assert_eq!(
            find("one-past-the-cache", "one-past-the-cache", false),
            Some((0, 18))
        );
        // Re-searching the evicted oldest compiles it again. The previous
        // newest is still cached, so that search does not.
        assert_eq!(
            find(&patterns[0], &patterns[0], false),
            Some((0, patterns[0].len()))
        );
        assert_eq!(find(newest, newest, false), Some((0, newest.len())));
        assert_eq!(COMPILE_COUNT.with(|count| count.get()), 2);
    }

    #[test]
    fn an_open_upper_bound_is_not_capped_and_an_empty_minimum_is_zero() {
        assert_eq!(find(r"a\{5,\}", &"a".repeat(1500), false), Some((0, 1500)));
        assert_eq!(find(r"a\{,2\}", "", false), Some((0, 0)));
        assert_eq!(find(r"a\{,2\}", "aaa", false), Some((0, 2)));
        assert_eq!(find(r"a\{1001,2000\}", &"a".repeat(1000), false), None);
        assert_eq!(find(r"\va{99999999999}", "a", false), None);
        // Greedy counted ranges still give characters back to the rest.
        assert_eq!(find(r"a\{2,4\}b", "aaab", false), Some((0, 4)));
        assert_eq!(find(r"a\{2,4\}b", "aaaab", false), Some((0, 5)));
        assert_eq!(find(r"a\{-2,4\}b", "aaab", false), Some((0, 4)));
        assert_eq!(find(r"a\{0\}b", "b", false), Some((0, 1)));
        assert_eq!(find(r"a\{0\}b", "ab", false), Some((1, 2)));
        let hit = find_captures(r"\(a\)\{3\}", "zaaa", false).unwrap();
        assert_eq!((hit.start, hit.end), (1, 4));
        assert_eq!(hit.groups, vec![Some((3, 4))]);
    }

    #[test]
    fn a_leading_literal_does_not_hide_classes_or_alternatives() {
        assert_eq!(find("[0-9][0-9]", "ab12", false), Some((2, 4)));
        assert_eq!(find(r"foo\|bar", "xxbar", false), Some((2, 5)));
        assert_eq!(find("a*", "bbb", false), Some((0, 0)));
        assert_eq!(find("x.z", "\n\nxyz", false), Some((2, 5)));
        assert_eq!(find("你你", "a你你", false), Some((1, 7)));
        let mut text = "x".repeat(5_000);
        text.push_str("NaN");
        assert_eq!(find(r"\cnan", &text, false), Some((5_000, 5_003)));
        // Non-ASCII case folding still goes through Unicode lowercase.
        assert_eq!(find("Σ", "σ", true), Some((0, "σ".len())));
        assert_eq!(find("Σ", "σ", false), None);
    }

    #[test]
    fn extra_groups_do_not_renumber_the_first_backreference() {
        let pattern = format!(r"\(q\){}\1", r"\(a\)".repeat(69));
        let text = format!("q{}q", "a".repeat(69));
        let hit = find_captures(&pattern, &text, false).unwrap();
        assert_eq!((hit.start, hit.end), (0, text.len()));
        assert_eq!(hit.groups.len(), MAX_GROUPS);
        assert_eq!(hit.groups[0], Some((0, 1)));
        // \9 with no ninth group matches empty, like a group that did not run.
        assert_eq!(find(r"\(a\)\9", "a", false), Some((0, 1)));
    }

    #[test]
    fn a_long_greedy_repeat_gives_characters_back() {
        // One stack frame per `a` used to fill an 8192-frame cap and drop
        // the choice that lets `ab` match, so this returned None.
        let text = format!("{}b", "a".repeat(10_000));
        assert_eq!(find("a*ab", &text, false), Some((0, text.len())));
        let longer = format!("{}b", "a".repeat(50_000));
        assert_eq!(find(".*b", &longer, false), Some((0, longer.len())));
        // More than one character has to be given back.
        let two = format!("{}ab", "a".repeat(10_000));
        assert_eq!(find("a*aab", &two, false), Some((0, two.len())));
        let captured = format!("{}b", "a".repeat(100));
        let hit = find_captures(r"\(a\)*ab", &captured, false).unwrap();
        assert_eq!((hit.start, hit.end), (0, captured.len()));
        assert_eq!(hit.groups, vec![Some((98, 99))]);
    }

    #[test]
    fn the_backtrack_stack_fails_closed_at_its_byte_budget() {
        let pattern = format!(r"{}a*ab", r"\(x\)".repeat(MAX_GROUPS));
        // A full capture vector plus a modest star still fits and matches.
        let modest = format!("{}{}b", "x".repeat(MAX_GROUPS), "a".repeat(1_000));
        assert_eq!(find(&pattern, &modest, false), Some((0, modest.len())));
        // The same star, long enough that saved states would pass the byte
        // budget, stops the search. It does not drop branches and keep going,
        // and it does not spend the time to allocate gigabytes.
        let one = stacked_frame_bytes(MAX_GROUPS * 2, 1);
        let too_many = MAX_STACK_BYTES / one + 64;
        let huge = format!("{}{}b", "x".repeat(MAX_GROUPS), "a".repeat(too_many));
        let started = std::time::Instant::now();
        assert_eq!(find(&pattern, &huge, false), None);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "stack budget took {:?}",
            started.elapsed()
        );
    }
}
