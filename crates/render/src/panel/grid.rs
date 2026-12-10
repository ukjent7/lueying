use std::ops::Range;

use super::{
    Estimate, GAP, GRID_COLS, GRID_ROWS, GRID_TEXT_PAD, Measure, Metrics, PAD_X, PAD_Y, Rect,
    STRIP_W, Scroll, cell_width,
};

#[derive(Clone, Copy)]
struct Cell {
    row: usize,
    column: usize,
    span: usize,
}

/// 屏内行和列,用于滚动后寻找覆盖同一位置的候选。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridAnchor {
    row: usize,
    column: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridStep {
    pub highlight: usize,
    /// 首行候选的绝对序号。
    pub scroll: usize,
}

/// 一次组合的棋盘行与格。用标准字号估算跨度,保证引擎与窗口在任意 DPI
/// 都得到相同的换行。窗口用实测字宽决定格内文字是否需要省略。
pub struct GridLayout {
    rows: Vec<usize>,
    cells: Vec<Cell>,
}

impl GridLayout {
    pub fn new<'a>(words: impl IntoIterator<Item = &'a str>) -> Self {
        let mut rows = Vec::new();
        let mut cells = Vec::new();
        let mut column = GRID_COLS;
        let pitch = cell_width(STRIP_W, 1.0) + GAP;
        let size = Metrics::standard().text;
        for word in words {
            let width = Estimate.width(word, size) + 2.0 * GRID_TEXT_PAD;
            let span = (((width + GAP) / pitch).ceil() as usize).clamp(1, GRID_COLS);
            if column + span > GRID_COLS {
                rows.push(cells.len());
                column = 0;
            }
            cells.push(Cell {
                row: rows.len() - 1,
                column,
                span,
            });
            column += span;
        }
        Self { rows, cells }
    }

    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    fn max_row(&self) -> usize {
        self.row_count().saturating_sub(GRID_ROWS)
    }

    fn start_row(&self, offset: usize) -> usize {
        self.cells
            .get(offset)
            .map_or(self.max_row(), |cell| cell.row.min(self.max_row()))
    }

    pub fn offset_at_row(&self, row: usize) -> usize {
        self.rows.get(row.min(self.max_row())).copied().unwrap_or(0)
    }

    pub fn window(&self, offset: usize) -> Range<usize> {
        let row = self.start_row(offset);
        self.offset_at_row(row)
            ..self
                .rows
                .get(row + GRID_ROWS)
                .copied()
                .unwrap_or(self.cells.len())
    }

    pub fn scroll(&self, offset: usize) -> Scroll {
        Scroll {
            offset: self.start_row(offset),
            len: self.row_count(),
            cap: GRID_ROWS,
        }
    }

    /// 打开棋盘时,尽量把高亮放在视口中部。
    pub fn centered_offset(&self, highlight: usize) -> usize {
        let row = self.cells.get(highlight).map_or(0, |cell| cell.row);
        self.offset_at_row(row.saturating_sub(GRID_ROWS / 2))
    }

    pub fn page_offset(&self, offset: usize, delta: i32) -> usize {
        let row = self.start_row(offset) as i64 + GRID_ROWS as i64 * i64::from(delta);
        self.offset_at_row(row.clamp(0, self.max_row() as i64) as usize)
    }

    pub fn anchor(&self, offset: usize, highlight: usize) -> Option<GridAnchor> {
        let cell = self.cells.get(highlight)?;
        Some(GridAnchor {
            row: cell
                .row
                .saturating_sub(self.start_row(offset))
                .min(GRID_ROWS - 1),
            column: cell.column,
        })
    }

    pub fn at_anchor(&self, offset: usize, anchor: GridAnchor) -> Option<usize> {
        let row = (self.start_row(offset) + anchor.row).min(self.row_count().saturating_sub(1));
        self.candidate_at(row, anchor.column)
    }

    fn candidate_at(&self, row: usize, column: usize) -> Option<usize> {
        let start = *self.rows.get(row)?;
        let end = self.rows.get(row + 1).copied().unwrap_or(self.cells.len());
        (start..end)
            .find(|&i| {
                let cell = self.cells[i];
                cell.column + cell.span > column
            })
            .or(Some(end - 1))
    }

    pub fn step(&self, highlight: usize, offset: usize, dc: i32, dr: i32) -> GridStep {
        let scroll = self.window(offset).start;
        let stay = GridStep { highlight, scroll };
        let Some(cell) = self.cells.get(highlight) else {
            return stay;
        };
        let target = if dr != 0 {
            let column = cell.column + (cell.span - 1) / 2;
            cell.row
                .checked_add_signed(dr.signum() as isize)
                .and_then(|row| self.candidate_at(row, column))
        } else {
            highlight
                .checked_add_signed(dc.signum() as isize)
                .filter(|&i| i < self.cells.len())
        };
        let Some(highlight) = target else {
            return stay;
        };
        let row = self.cells[highlight].row;
        let first = self.start_row(scroll);
        let first = first.clamp(row.saturating_sub(GRID_ROWS - 1), row);
        GridStep {
            highlight,
            scroll: self.offset_at_row(first),
        }
    }

    pub(super) fn rects(&self, metrics: &Metrics) -> Vec<Rect> {
        let scale = metrics.scale();
        let gap = GAP * scale;
        let pitch = cell_width(STRIP_W * scale, scale) + gap;
        self.cells
            .iter()
            .map(|cell| {
                Rect::from_xywh(
                    PAD_X * scale + cell.column as f32 * pitch,
                    PAD_Y * scale + cell.row as f32 * metrics.row,
                    cell.span as f32 * pitch - gap,
                    metrics.visual_row(),
                )
            })
            .collect()
    }
}
