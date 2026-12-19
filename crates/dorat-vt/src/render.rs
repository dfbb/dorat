use std::ptr;

use ghostty_vt_sys as sys;
use smallvec::SmallVec;

use crate::{Rgb, Terminal, VtError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderDirty {
    Clean,
    Partial,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorStyle {
    Bar,
    Block,
    Underline,
    BlockHollow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorRenderState {
    pub visible: bool,
    pub viewport_visible: bool,
    pub col: u16,
    pub row: u16,
    pub wide_tail: bool,
    pub style: CursorStyle,
    pub blinking: bool,
    pub password_input: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnderlineStyle {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellFlags {
    pub bold: bool,
    pub italic: bool,
    pub faint: bool,
    pub blink: bool,
    pub inverse: bool,
    pub invisible: bool,
    pub strikethrough: bool,
    pub overline: bool,
    pub underline: UnderlineStyle,
    pub selected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderCell {
    pub grapheme: SmallVec<[char; 4]>,
    pub cell_span: u8,
    pub fg: Rgb,
    pub bg: Option<Rgb>,
    pub underline_color: Option<Rgb>,
    pub flags: CellFlags,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderRow {
    pub y: u16,
    pub dirty: bool,
    pub cells: Vec<RenderCell>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderFrame {
    pub cols: u16,
    pub rows: u16,
    pub dirty: RenderDirty,
    pub cursor: CursorRenderState,
    pub default_fg: Rgb,
    pub default_bg: Rgb,
    pub cursor_color: Option<Rgb>,
    pub rows_data: Vec<RenderRow>,
    pub overscan_above: Option<RenderRow>,
    pub overscan_below: Option<RenderRow>,
}

pub struct RenderState {
    state: sys::GhosttyRenderState,
    row_iter: sys::GhosttyRenderStateRowIterator,
    row_cells: sys::GhosttyRenderStateRowCells,
    utf8_scratch: Vec<u8>,
}

// SAFETY: Owned exclusively by single thread / Mutex.
unsafe impl Send for RenderState {}

impl Drop for RenderState {
    fn drop(&mut self) {
        unsafe {
            if !self.row_cells.is_null() {
                sys::ghostty_render_state_row_cells_free(self.row_cells);
            }
            if !self.row_iter.is_null() {
                sys::ghostty_render_state_row_iterator_free(self.row_iter);
            }
            if !self.state.is_null() {
                sys::ghostty_render_state_free(self.state);
            }
        }
    }
}

impl RenderState {
    pub fn new() -> Result<Self, VtError> {
        let mut state = ptr::null_mut();
        let mut row_iter = ptr::null_mut();
        let mut row_cells = ptr::null_mut();
        unsafe {
            VtError::check(sys::ghostty_render_state_new(ptr::null(), &mut state))?;
            if let Err(e) = VtError::check(sys::ghostty_render_state_row_iterator_new(
                ptr::null(),
                &mut row_iter,
            )) {
                sys::ghostty_render_state_free(state);
                return Err(e);
            }
            if let Err(e) = VtError::check(sys::ghostty_render_state_row_cells_new(
                ptr::null(),
                &mut row_cells,
            )) {
                sys::ghostty_render_state_row_iterator_free(row_iter);
                sys::ghostty_render_state_free(state);
                return Err(e);
            }
        }
        Ok(Self {
            state,
            row_iter,
            row_cells,
            utf8_scratch: vec![0u8; 64],
        })
    }

    /// Marks all render-state dirty flags (global + per-row) as consumed so
    /// subsequent idle `update()` calls report `RenderDirty::Clean`.
    pub fn clean(&mut self) -> Result<(), VtError> {
        VtError::check(unsafe { sys::ghostty_render_state_clean(self.state) })
    }

    /// Requests extra overscan rows above and below the viewport on subsequent `update()` calls.
    pub fn set_overscan(&mut self, above: u16, below: u16) -> Result<(), VtError> {
        let req = sys::GhosttyRenderStateOverscan { above, below };
        VtError::check(unsafe {
            sys::ghostty_render_state_set(
                self.state,
                sys::GHOSTTY_RENDER_STATE_OPT_OVERSCAN,
                (&req as *const sys::GhosttyRenderStateOverscan).cast(),
            )
        })
    }

    pub fn update(&mut self, term: &Terminal) -> Result<RenderFrame, VtError> {
        VtError::check(unsafe { sys::ghostty_render_state_update(self.state, term.raw) })?;

        let mut cols: u16 = 0;
        let mut rows: u16 = 0;
        let mut dirty_raw: sys::GhosttyRenderStateDirty = sys::GHOSTTY_RENDER_STATE_DIRTY_FALSE;
        let mut cursor_raw = sys::GhosttyRenderStateCursor {
            size: std::mem::size_of::<sys::GhosttyRenderStateCursor>(),
            viewport_has_value: false,
            viewport_x: 0,
            viewport_y: 0,
            wide_tail: false,
            visible: true,
            blinking: false,
            password_input: false,
            visual_style: sys::GHOSTTY_CURSOR_STYLE_BLOCK,
        };
        let mut colors_raw = sys::GhosttyRenderStateColors {
            size: std::mem::size_of::<sys::GhosttyRenderStateColors>(),
            background: sys::GhosttyColorRgb::default(),
            foreground: sys::GhosttyColorRgb::default(),
            cursor: sys::GhosttyColorRgb::default(),
            cursor_has_value: false,
            palette: [sys::GhosttyColorRgb::default(); 256],
        };

        unsafe {
            VtError::check(sys::ghostty_render_state_get(
                self.state,
                sys::GHOSTTY_RENDER_STATE_DATA_COLS,
                (&mut cols as *mut u16).cast(),
            ))?;
            VtError::check(sys::ghostty_render_state_get(
                self.state,
                sys::GHOSTTY_RENDER_STATE_DATA_ROWS,
                (&mut rows as *mut u16).cast(),
            ))?;
            VtError::check(sys::ghostty_render_state_get(
                self.state,
                sys::GHOSTTY_RENDER_STATE_DATA_DIRTY,
                (&mut dirty_raw as *mut sys::GhosttyRenderStateDirty).cast(),
            ))?;
            VtError::check(sys::ghostty_render_state_get(
                self.state,
                sys::GHOSTTY_RENDER_STATE_DATA_CURSOR,
                (&mut cursor_raw as *mut sys::GhosttyRenderStateCursor).cast(),
            ))?;
            VtError::check(sys::ghostty_render_state_get(
                self.state,
                sys::GHOSTTY_RENDER_STATE_DATA_COLORS,
                (&mut colors_raw as *mut sys::GhosttyRenderStateColors).cast(),
            ))?;
            VtError::check(sys::ghostty_render_state_get(
                self.state,
                sys::GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR,
                (&mut self.row_iter as *mut sys::GhosttyRenderStateRowIterator).cast(),
            ))?;
        }

        let default_fg: Rgb = colors_raw.foreground.into();
        let default_bg: Rgb = colors_raw.background.into();
        let cursor_color = if colors_raw.cursor_has_value {
            Some(colors_raw.cursor.into())
        } else {
            None
        };

        let mut rows_data = Vec::with_capacity(rows as usize);
        let mut overscan_above: Option<RenderRow> = None;
        let mut overscan_below: Option<RenderRow> = None;
        let rows_i32 = i32::from(rows);

        while unsafe { sys::ghostty_render_state_row_iterator_next(self.row_iter) } {
            let mut viewport_y: i32 = 0;
            let mut row_dirty = false;
            unsafe {
                VtError::check(sys::ghostty_render_state_row_get(
                    self.row_iter,
                    sys::GHOSTTY_RENDER_STATE_ROW_DATA_VIEWPORT_Y,
                    (&mut viewport_y as *mut i32).cast(),
                ))?;
            }
            if viewport_y < -1 || viewport_y > rows_i32 {
                continue;
            }
            unsafe {
                let _ = sys::ghostty_render_state_row_get(
                    self.row_iter,
                    sys::GHOSTTY_RENDER_STATE_ROW_DATA_DIRTY,
                    (&mut row_dirty as *mut bool).cast(),
                );
                VtError::check(sys::ghostty_render_state_row_get(
                    self.row_iter,
                    sys::GHOSTTY_RENDER_STATE_ROW_DATA_CELLS,
                    (&mut self.row_cells as *mut sys::GhosttyRenderStateRowCells).cast(),
                ))?;
            }

            let mut cells = Vec::with_capacity(cols as usize);
            while unsafe { sys::ghostty_render_state_row_cells_next(self.row_cells) } {
                let mut raw_cell: sys::GhosttyCell = 0;
                let mut wide: sys::GhosttyCellWide = sys::GHOSTTY_CELL_WIDE_NARROW;
                unsafe {
                    let _ = sys::ghostty_render_state_row_cells_get(
                        self.row_cells,
                        sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_RAW,
                        (&mut raw_cell as *mut sys::GhosttyCell).cast(),
                    );
                    let _ = sys::ghostty_cell_get(
                        raw_cell,
                        sys::GHOSTTY_CELL_DATA_WIDE,
                        (&mut wide as *mut sys::GhosttyCellWide).cast(),
                    );
                }

                let cell_span = match wide {
                    sys::GHOSTTY_CELL_WIDE_WIDE => 2,
                    sys::GHOSTTY_CELL_WIDE_SPACER_TAIL | sys::GHOSTTY_CELL_WIDE_SPACER_HEAD => 0,
                    _ => 1,
                };

                let grapheme = self.read_cell_grapheme();

                let mut fg_raw = sys::GhosttyColorRgb::default();
                let fg = if unsafe {
                    sys::ghostty_render_state_row_cells_get(
                        self.row_cells,
                        sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_FG_COLOR,
                        (&mut fg_raw as *mut sys::GhosttyColorRgb).cast(),
                    )
                } == sys::GHOSTTY_SUCCESS
                {
                    fg_raw.into()
                } else {
                    default_fg
                };

                let mut bg_raw = sys::GhosttyColorRgb::default();
                let bg = if unsafe {
                    sys::ghostty_render_state_row_cells_get(
                        self.row_cells,
                        sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_BG_COLOR,
                        (&mut bg_raw as *mut sys::GhosttyColorRgb).cast(),
                    )
                } == sys::GHOSTTY_SUCCESS
                {
                    Some(bg_raw.into())
                } else {
                    None
                };

                let mut selected = false;
                let mut has_styling = false;
                unsafe {
                    let _ = sys::ghostty_render_state_row_cells_get(
                        self.row_cells,
                        sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_SELECTED,
                        (&mut selected as *mut bool).cast(),
                    );
                    let _ = sys::ghostty_render_state_row_cells_get(
                        self.row_cells,
                        sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_HAS_STYLING,
                        (&mut has_styling as *mut bool).cast(),
                    );
                }

                let mut flags = CellFlags {
                    selected,
                    ..Default::default()
                };
                let mut underline_color = None;
                if has_styling {
                    let mut style = sys::GhosttyStyle {
                        fg_color: sys::GhosttyStyleColor {
                            tag: 0,
                            value: sys::GhosttyStyleColorValue { palette: 0 },
                        },
                        bg_color: sys::GhosttyStyleColor {
                            tag: 0,
                            value: sys::GhosttyStyleColorValue { palette: 0 },
                        },
                        underline_color: sys::GhosttyStyleColor {
                            tag: 0,
                            value: sys::GhosttyStyleColorValue { palette: 0 },
                        },
                        flags: 0,
                        reserved: 0,
                    };
                    if unsafe {
                        sys::ghostty_render_state_row_cells_get(
                            self.row_cells,
                            sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE,
                            (&mut style as *mut sys::GhosttyStyle).cast(),
                        )
                    } == sys::GHOSTTY_SUCCESS
                    {
                        flags.bold = (style.flags & sys::GHOSTTY_STYLE_FLAG_BOLD) != 0;
                        flags.italic = (style.flags & sys::GHOSTTY_STYLE_FLAG_ITALIC) != 0;
                        flags.faint = (style.flags & sys::GHOSTTY_STYLE_FLAG_FAINT) != 0;
                        flags.blink = (style.flags & sys::GHOSTTY_STYLE_FLAG_BLINK) != 0;
                        flags.inverse = (style.flags & sys::GHOSTTY_STYLE_FLAG_INVERSE) != 0;
                        flags.invisible = (style.flags & sys::GHOSTTY_STYLE_FLAG_INVISIBLE) != 0;
                        flags.strikethrough =
                            (style.flags & sys::GHOSTTY_STYLE_FLAG_STRIKETHROUGH) != 0;
                        flags.overline = (style.flags & sys::GHOSTTY_STYLE_FLAG_OVERLINE) != 0;
                        let ul = (style.flags & sys::GHOSTTY_STYLE_UNDERLINE_MASK)
                            >> sys::GHOSTTY_STYLE_UNDERLINE_SHIFT;
                        flags.underline = match ul {
                            1 => UnderlineStyle::Single,
                            2 => UnderlineStyle::Double,
                            3 => UnderlineStyle::Curly,
                            4 => UnderlineStyle::Dotted,
                            5 => UnderlineStyle::Dashed,
                            _ => UnderlineStyle::None,
                        };
                        underline_color = match style.underline_color.tag {
                            sys::GHOSTTY_STYLE_COLOR_RGB => {
                                Some(unsafe { style.underline_color.value.rgb }.into())
                            }
                            sys::GHOSTTY_STYLE_COLOR_PALETTE => {
                                let idx = unsafe { style.underline_color.value.palette } as usize;
                                Some(colors_raw.palette[idx].into())
                            }
                            _ => None,
                        };
                    }
                }

                cells.push(RenderCell {
                    grapheme,
                    cell_span,
                    fg,
                    bg,
                    underline_color,
                    flags,
                });
            }

            normalize_wide_selection_row(&mut cells);

            if viewport_y == -1 {
                overscan_above = Some(RenderRow {
                    y: 0,
                    dirty: row_dirty,
                    cells,
                });
            } else if viewport_y == rows_i32 {
                overscan_below = Some(RenderRow {
                    y: rows,
                    dirty: row_dirty,
                    cells,
                });
            } else {
                rows_data.push(RenderRow {
                    y: viewport_y as u16,
                    dirty: row_dirty,
                    cells,
                });
            }
        }

        let dirty = match dirty_raw {
            sys::GHOSTTY_RENDER_STATE_DIRTY_FULL => RenderDirty::Full,
            sys::GHOSTTY_RENDER_STATE_DIRTY_PARTIAL => RenderDirty::Partial,
            _ => RenderDirty::Clean,
        };

        let cursor_style = match cursor_raw.visual_style {
            sys::GHOSTTY_CURSOR_STYLE_BAR => CursorStyle::Bar,
            sys::GHOSTTY_CURSOR_STYLE_UNDERLINE => CursorStyle::Underline,
            sys::GHOSTTY_CURSOR_STYLE_BLOCK_HOLLOW => CursorStyle::BlockHollow,
            _ => CursorStyle::Block,
        };

        let frame = RenderFrame {
            cols,
            rows,
            dirty,
            cursor: CursorRenderState {
                visible: cursor_raw.visible,
                viewport_visible: cursor_raw.viewport_has_value,
                col: cursor_raw.viewport_x,
                row: cursor_raw.viewport_y,
                wide_tail: cursor_raw.wide_tail,
                style: cursor_style,
                blinking: cursor_raw.blinking,
                password_input: cursor_raw.password_input,
            },
            default_fg,
            default_bg,
            cursor_color,
            rows_data,
            overscan_above,
            overscan_below,
        };
        self.clean()?;
        Ok(frame)
    }

    fn read_cell_grapheme(&mut self) -> SmallVec<[char; 4]> {
        let mut gbuf = sys::GhosttyBuffer {
            ptr: self.utf8_scratch.as_mut_ptr(),
            cap: self.utf8_scratch.len(),
            len: 0,
        };
        let mut rc = unsafe {
            sys::ghostty_render_state_row_cells_get(
                self.row_cells,
                sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8,
                (&mut gbuf as *mut sys::GhosttyBuffer).cast(),
            )
        };
        if rc == sys::GHOSTTY_OUT_OF_SPACE && gbuf.len > self.utf8_scratch.len() {
            self.utf8_scratch.resize(gbuf.len, 0);
            gbuf.ptr = self.utf8_scratch.as_mut_ptr();
            gbuf.cap = self.utf8_scratch.len();
            gbuf.len = 0;
            rc = unsafe {
                sys::ghostty_render_state_row_cells_get(
                    self.row_cells,
                    sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8,
                    (&mut gbuf as *mut sys::GhosttyBuffer).cast(),
                )
            };
        }
        if rc == sys::GHOSTTY_SUCCESS && gbuf.len > 0 {
            let s = std::str::from_utf8(&self.utf8_scratch[..gbuf.len]).unwrap_or("");
            s.chars().collect()
        } else {
            SmallVec::new()
        }
    }
}

/// Synchronizes `flags.selected` across every `(wide, spacer_tail)` cell pair in a rendered row.
///
/// Ghostty's native renderer treats a `.spacer_tail` at column `x` as selected whenever column
/// `x - 1` falls within the row's selection bounds, whereas Ghostty's C render-state API only
/// tests `x >= sel[0] && x <= sel[1]`. Running this O(cols) pass over every emitted row
/// (viewport rows plus overscan rows) guarantees wide glyphs are never half-selected.
fn normalize_wide_selection_row(cells: &mut [RenderCell]) {
    let mut i = 0;
    while i + 1 < cells.len() {
        if cells[i].cell_span == 2 && cells[i + 1].cell_span == 0 {
            let selected = cells[i].flags.selected || cells[i + 1].flags.selected;
            cells[i].flags.selected = selected;
            cells[i + 1].flags.selected = selected;
            i += 2;
        } else {
            i += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_cell(ch: Option<char>, cell_span: u8, selected: bool) -> RenderCell {
        let mut grapheme = SmallVec::new();
        if let Some(c) = ch {
            grapheme.push(c);
        }
        RenderCell {
            grapheme,
            cell_span,
            fg: Rgb::new(255, 255, 255),
            bg: None,
            underline_color: None,
            flags: CellFlags {
                selected,
                ..Default::default()
            },
        }
    }

    #[test]
    fn normalize_wide_selection_row_syncs_head_and_spacer_tail() {
        let mut row = vec![
            mk_cell(Some('A'), 1, true),
            mk_cell(Some('中'), 2, true),
            mk_cell(None, 0, false),
            mk_cell(Some('文'), 2, false),
            mk_cell(None, 0, true),
            mk_cell(Some('字'), 2, false),
            mk_cell(None, 0, false),
            mk_cell(Some('B'), 1, false),
        ];
        normalize_wide_selection_row(&mut row);
        let sel: Vec<bool> = row.iter().map(|c| c.flags.selected).collect();
        assert_eq!(sel, vec![true, true, true, true, true, false, false, false]);
    }
}
