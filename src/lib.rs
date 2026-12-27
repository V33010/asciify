use numpy::PyReadonlyArray3;
use pyo3::prelude::*;
use pyo3::types::PyString;
use std::cell::RefCell;
use std::io::Write;

/// Precomputed decimal strings for all `u8` values (0..=255).
/// Eliminates integer division/modulo in the ANSI formatting hot loop.
const U8_DEC: [&str; 256] = [
    "0", "1", "2", "3", "4", "5", "6", "7", "8", "9",
    "10", "11", "12", "13", "14", "15", "16", "17", "18", "19",
    "20", "21", "22", "23", "24", "25", "26", "27", "28", "29",
    "30", "31", "32", "33", "34", "35", "36", "37", "38", "39",
    "40", "41", "42", "43", "44", "45", "46", "47", "48", "49",
    "50", "51", "52", "53", "54", "55", "56", "57", "58", "59",
    "60", "61", "62", "63", "64", "65", "66", "67", "68", "69",
    "70", "71", "72", "73", "74", "75", "76", "77", "78", "79",
    "80", "81", "82", "83", "84", "85", "86", "87", "88", "89",
    "90", "91", "92", "93", "94", "95", "96", "97", "98", "99",
    "100", "101", "102", "103", "104", "105", "106", "107", "108", "109",
    "110", "111", "112", "113", "114", "115", "116", "117", "118", "119",
    "120", "121", "122", "123", "124", "125", "126", "127", "128", "129",
    "130", "131", "132", "133", "134", "135", "136", "137", "138", "139",
    "140", "141", "142", "143", "144", "145", "146", "147", "148", "149",
    "150", "151", "152", "153", "154", "155", "156", "157", "158", "159",
    "160", "161", "162", "163", "164", "165", "166", "167", "168", "169",
    "170", "171", "172", "173", "174", "175", "176", "177", "178", "179",
    "180", "181", "182", "183", "184", "185", "186", "187", "188", "189",
    "190", "191", "192", "193", "194", "195", "196", "197", "198", "199",
    "200", "201", "202", "203", "204", "205", "206", "207", "208", "209",
    "210", "211", "212", "213", "214", "215", "216", "217", "218", "219",
    "220", "221", "222", "223", "224", "225", "226", "227", "228", "229",
    "230", "231", "232", "233", "234", "235", "236", "237", "238", "239",
    "240", "241", "242", "243", "244", "245", "246", "247", "248", "249",
    "250", "251", "252", "253", "254", "255",
];

/// DEC Mode 2026 synchronized output markers for tear-free atomic frame paints.
const SYNC_START: &str = "\x1b[?2026h";
const SYNC_END: &str = "\x1b[?2026l";
const CURSOR_HOME: &str = "\x1b[H";

/// Per-channel delta threshold for differential video rendering.
/// Suppresses invisible +/-1..4 H.264/VP9 compression jitter without visible loss.
const COLOR_DIFF_THRESHOLD: u8 = 4;

#[derive(Default)]
struct PrevFrameState {
    rows: usize,
    cols: usize,
    rgb: Vec<u8>,
}

thread_local! {
    /// Reused on each render call on a given Python worker thread.
    static OUTPUT_BUFFER: RefCell<String> = RefCell::new(String::new());

    /// Last rendered RGB frame for frame-to-frame differential video updates.
    static PREV_FRAME_STATE: RefCell<PrevFrameState> = RefCell::new(PrevFrameState::default());
}

/// Accepts either a plain Python `str` (zero per-character heap allocation) or
/// a `list[str]` (full backward compatibility with existing callers/tests).
#[derive(FromPyObject)]
enum CharsetInput<'py> {
    Str(Bound<'py, PyString>),
    List(Vec<String>),
}

/// Borrowed per-character slices extracted from `CharsetInput`.
enum CharsetSlices<'a> {
    FromStr(Vec<&'a str>),
    FromList(Vec<&'a str>),
}

impl<'a> CharsetSlices<'a> {
    #[inline]
    fn as_slice(&self) -> &[&'a str] {
        match self {
            CharsetSlices::FromStr(v) | CharsetSlices::FromList(v) => v.as_slice(),
        }
    }
}

fn extract_charset<'a>(
    input: &'a CharsetInput<'a>,
    str_backing: &'a mut Option<&'a str>,
) -> PyResult<CharsetSlices<'a>> {
    match input {
        CharsetInput::Str(py_str) => {
            let s = py_str.to_str()?;
            if s.is_empty() {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "Charset must be a non-empty string.",
                ));
            }
            *str_backing = Some(s);
            let s_ref = str_backing.unwrap();
            let mut slices = Vec::with_capacity(s_ref.len());
            for (idx, ch) in s_ref.char_indices() {
                slices.push(&s_ref[idx..idx + ch.len_utf8()]);
            }
            Ok(CharsetSlices::FromStr(slices))
        }
        CharsetInput::List(list) => {
            if list.is_empty() {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "Charset must be a non-empty string.",
                ));
            }
            let slices = list.iter().map(String::as_str).collect();
            Ok(CharsetSlices::FromList(slices))
        }
    }
}

/// Build a 256-entry integer lookup table for pixel intensity -> charset index.
#[inline]
fn build_charset_lut(charset_len: usize) -> [usize; 256] {
    let max_idx = charset_len - 1;
    let mut lut = [0usize; 256];

    for (value, slot) in lut.iter_mut().enumerate() {
        *slot = value * max_idx / 255;
    }

    lut
}

#[inline]
fn max_charset_byte_len(charset: &[&str]) -> usize {
    charset.iter().map(|s| s.len()).max().unwrap_or(1)
}

#[inline(always)]
fn unpack_rgb<const BGR: bool>(c0: u8, c1: u8, c2: u8) -> (u8, u8, u8) {
    if BGR {
        (c2, c1, c0)
    } else {
        (c0, c1, c2)
    }
}

#[inline]
fn color_buffer_capacity(rows: usize, cols: usize, max_char_len: usize) -> usize {
    // Worst-case per pixel: "\x1b[38;2;255;255;255m" (19 bytes) + char + "."
    // plus "\x1b[0m\n" (5 bytes) once per row.
    rows.saturating_mul(
        cols.saturating_mul(max_char_len.saturating_add(20))
            .saturating_add(5),
    )
}

#[inline]
fn grayscale_buffer_capacity(rows: usize, cols: usize, max_char_len: usize) -> usize {
    rows.saturating_mul(
        cols.saturating_mul(max_char_len.saturating_add(1)),
    )
    .saturating_add(rows)
}

#[inline]
fn fill_buffer_capacity(rows: usize, cols: usize) -> usize {
    // Worst-case per pixel: "\x1b[48;2;255;255;255m  " (21 bytes),
    // plus "\x1b[0m\n" (5 bytes) once per row.
    rows.saturating_mul(cols.saturating_mul(21).saturating_add(5))
}

#[inline]
fn fill_hd_buffer_capacity(rows: usize, cols: usize) -> usize {
    // Two input rows pack into one terminal line.
    // Worst-case per cell: "\x1b[38;2;255;255;255;48;2;255;255;255m▀" (39 bytes),
    // plus "\x1b[0m\n" (5 bytes) once per output line.
    let out_rows = rows.div_ceil(2);
    out_rows.saturating_mul(cols.saturating_mul(39).saturating_add(5))
}

/// Reuse the per-thread Rust output buffer. When `write_stdout` is true, flush
/// directly to `std::io::stdout()` without allocating a Python `str` copy.
fn with_reused_output_buffer<'py, F>(
    py: Python<'py>,
    capacity: usize,
    write_stdout: bool,
    render: F,
) -> PyResult<Py<PyString>>
where
    F: FnOnce(&mut String) -> PyResult<()>,
{
    OUTPUT_BUFFER.with(|buffer| {
        let mut output = buffer.borrow_mut();
        output.clear();

        let current_capacity = output.capacity();
        if current_capacity < capacity {
            output.reserve(capacity - current_capacity);
        }

        render(&mut output)?;

        if write_stdout {
            if !output.is_empty() {
                let mut stdout = std::io::stdout().lock();
                stdout
                    .write_all(output.as_bytes())
                    .map_err(|e| pyo3::exceptions::PyOSError::new_err(e.to_string()))?;
                stdout
                    .flush()
                    .map_err(|e| pyo3::exceptions::PyOSError::new_err(e.to_string()))?;
            }
            return Ok(PyString::new(py, "").unbind());
        }

        Ok(PyString::new(py, output.as_str()).unbind())
    })
}

/// Append a u8 decimal string via a branchless 256-entry lookup table.
#[inline(always)]
fn push_u8_decimal(output: &mut String, value: u8) {
    output.push_str(U8_DEC[value as usize]);
}

/// Append a positive usize decimal (used for 1-based ANSI cursor coordinates).
#[inline(always)]
fn push_usize_decimal(output: &mut String, mut value: usize) {
    if value < 256 {
        output.push_str(U8_DEC[value]);
        return;
    }
    let mut buf = [0u8; 20];
    let mut idx = buf.len();
    while value > 0 {
        idx -= 1;
        buf[idx] = b'0' + (value % 10) as u8;
        value /= 10;
    }
    if let Ok(s) = std::str::from_utf8(&buf[idx..]) {
        output.push_str(s);
    }
}

#[inline(always)]
fn push_cursor_pos(output: &mut String, row_1based: usize, col_1based: usize) {
    output.push_str("\x1b[");
    push_usize_decimal(output, row_1based);
    output.push(';');
    push_usize_decimal(output, col_1based);
    output.push('H');
}

#[inline(always)]
fn push_rgb_params(output: &mut String, r: u8, g: u8, b: u8) {
    push_u8_decimal(output, r);
    output.push(';');
    push_u8_decimal(output, g);
    output.push(';');
    push_u8_decimal(output, b);
}

#[inline(always)]
fn push_rgb_commas(output: &mut String, r: u8, g: u8, b: u8) {
    push_u8_decimal(output, r);
    output.push(',');
    push_u8_decimal(output, g);
    output.push(',');
    push_u8_decimal(output, b);
}

#[inline(always)]
fn rgb_changed(a: (u8, u8, u8), b: (u8, u8, u8), threshold: u8) -> bool {
    a.0.abs_diff(b.0) > threshold
        || a.1.abs_diff(b.1) > threshold
        || a.2.abs_diff(b.2) > threshold
}

#[inline(always)]
fn push_color_pixel(
    output: &mut String,
    rgb: (u8, u8, u8),
    charset: &[&str],
    charset_lut: &[usize; 256],
    prev_fg: &mut Option<(u8, u8, u8)>,
) {
    let max_val = rgb.0.max(rgb.1).max(rgb.2);
    let safe_idx = charset_lut[max_val as usize];

    if *prev_fg != Some(rgb) {
        output.push_str("\x1b[38;2;");
        push_rgb_params(output, rgb.0, rgb.1, rgb.2);
        output.push('m');
        *prev_fg = Some(rgb);
    }
    output.push_str(charset[safe_idx]);
    output.push('.');
}

#[inline(always)]
fn push_fill_pixel(
    output: &mut String,
    rgb: (u8, u8, u8),
    prev_bg: &mut Option<(u8, u8, u8)>,
) {
    if *prev_bg != Some(rgb) {
        output.push_str("\x1b[48;2;");
        push_rgb_params(output, rgb.0, rgb.1, rgb.2);
        output.push('m');
        *prev_bg = Some(rgb);
    }
    output.push_str("  ");
}

#[inline(always)]
fn push_fill_hd_cell(
    output: &mut String,
    top: (u8, u8, u8),
    bot: (u8, u8, u8),
    prev_fg: &mut Option<(u8, u8, u8)>,
    prev_bg: &mut Option<(u8, u8, u8)>,
) {
    // When top and bottom pixels match, a single background-colored space
    // fills the full cell with zero transparent area and avoids updating fg.
    if top == bot {
        if *prev_bg != Some(top) {
            output.push_str("\x1b[48;2;");
            push_rgb_params(output, top.0, top.1, top.2);
            output.push('m');
            *prev_bg = Some(top);
        }
        output.push(' ');
        return;
    }

    let fg_changed = *prev_fg != Some(top);
    let bg_changed = *prev_bg != Some(bot);

    match (fg_changed, bg_changed) {
        (true, true) => {
            output.push_str("\x1b[38;2;");
            push_rgb_params(output, top.0, top.1, top.2);
            output.push_str(";48;2;");
            push_rgb_params(output, bot.0, bot.1, bot.2);
            output.push('m');
            *prev_fg = Some(top);
            *prev_bg = Some(bot);
        }
        (true, false) => {
            output.push_str("\x1b[38;2;");
            push_rgb_params(output, top.0, top.1, top.2);
            output.push('m');
            *prev_fg = Some(top);
        }
        (false, true) => {
            output.push_str("\x1b[48;2;");
            push_rgb_params(output, bot.0, bot.1, bot.2);
            output.push('m');
            *prev_bg = Some(bot);
        }
        (false, false) => {}
    }

    // Upper half-block: foreground fills top half, background fills bottom half.
    output.push('▀');
}

/// Render a contiguous RGB/BGR array without ndarray index lookups,
/// deduplicating adjacent foreground colors and resetting once per line.
fn render_color_contiguous<const BGR: bool>(
    output: &mut String,
    data: &[u8],
    rows: usize,
    cols: usize,
    channels: usize,
    charset: &[&str],
    charset_lut: &[usize; 256],
) {
    if cols == 0 {
        for _ in 0..rows {
            output.push('\n');
        }
        return;
    }

    let row_len = cols * channels;

    for row in data.chunks_exact(row_len).take(rows) {
        let mut prev_fg: Option<(u8, u8, u8)> = None;
        for pixel in row.chunks_exact(channels).take(cols) {
            let rgb = unpack_rgb::<BGR>(pixel[0], pixel[1], pixel[2]);
            push_color_pixel(output, rgb, charset, charset_lut, &mut prev_fg);
        }
        output.push_str("\x1b[0m\n");
    }
}

fn render_fill_contiguous<const BGR: bool>(
    output: &mut String,
    data: &[u8],
    rows: usize,
    cols: usize,
    channels: usize,
) {
    if cols == 0 {
        for _ in 0..rows {
            output.push('\n');
        }
        return;
    }

    let row_len = cols * channels;

    for row in data.chunks_exact(row_len).take(rows) {
        let mut prev_bg: Option<(u8, u8, u8)> = None;
        for pixel in row.chunks_exact(channels).take(cols) {
            let rgb = unpack_rgb::<BGR>(pixel[0], pixel[1], pixel[2]);
            push_fill_pixel(output, rgb, &mut prev_bg);
        }
        output.push_str("\x1b[0m\n");
    }
}

fn render_fill_hd_contiguous<const BGR: bool>(
    output: &mut String,
    data: &[u8],
    rows: usize,
    cols: usize,
    channels: usize,
) {
    if cols == 0 {
        for _ in 0..rows.div_ceil(2) {
            output.push('\n');
        }
        return;
    }

    let row_len = cols * channels;
    let mut r = 0;

    while r < rows {
        let top_start = r * row_len;
        let top_row = &data[top_start..top_start + row_len];
        let bot_row = if r + 1 < rows {
            let bot_start = (r + 1) * row_len;
            &data[bot_start..bot_start + row_len]
        } else {
            // Odd height: mirror final row so the bottom half is also filled.
            top_row
        };

        let mut prev_fg: Option<(u8, u8, u8)> = None;
        let mut prev_bg: Option<(u8, u8, u8)> = None;

        for (top_px, bot_px) in top_row
            .chunks_exact(channels)
            .zip(bot_row.chunks_exact(channels))
            .take(cols)
        {
            let top = unpack_rgb::<BGR>(top_px[0], top_px[1], top_px[2]);
            let bot = unpack_rgb::<BGR>(bot_px[0], bot_px[1], bot_px[2]);
            push_fill_hd_cell(output, top, bot, &mut prev_fg, &mut prev_bg);
        }

        output.push_str("\x1b[0m\n");
        r += 2;
    }
}

/// Extract an RGB pixel at `(r, c)` from a strided array, applying optional BGR->RGB swap.
#[inline(always)]
fn read_rgb_strided<const BGR: bool>(
    array: &numpy::ndarray::ArrayView3<u8>,
    r: usize,
    c: usize,
) -> (u8, u8, u8) {
    let c0 = *array.get([r, c, 0]).unwrap_or(&0);
    let c1 = *array.get([r, c, 1]).unwrap_or(&0);
    let c2 = *array.get([r, c, 2]).unwrap_or(&0);
    unpack_rgb::<BGR>(c0, c1, c2)
}

/// Copy an RGB or BGR frame into a tightly-packed 3-byte-per-pixel RGB buffer.
fn store_rgb_frame<const BGR: bool>(
    dest: &mut Vec<u8>,
    array: &numpy::ndarray::ArrayView3<u8>,
    contiguous: Option<&[u8]>,
    rows: usize,
    cols: usize,
    channels: usize,
) {
    let needed = rows.saturating_mul(cols).saturating_mul(3);
    dest.clear();
    if dest.capacity() < needed {
        dest.reserve(needed - dest.capacity());
    }
    if let Some(data) = contiguous {
        if channels == 3 && !BGR {
            dest.extend_from_slice(&data[..needed]);
            return;
        }
        if channels >= 3 {
            for px in data.chunks_exact(channels).take(rows * cols) {
                let (rv, gv, bv) = unpack_rgb::<BGR>(px[0], px[1], px[2]);
                dest.push(rv);
                dest.push(gv);
                dest.push(bv);
            }
            return;
        }
    }
    for r in 0..rows {
        for c in 0..cols {
            let (rv, gv, bv) = read_rgb_strided::<BGR>(array, r, c);
            dest.push(rv);
            dest.push(gv);
            dest.push(bv);
        }
    }
}

/// Fast contiguous 3-channel differential loop for `--fill`.
fn diff_fill_contiguous<const BGR: bool>(
    output: &mut String,
    data: &[u8],
    prev_rgb: &mut [u8],
    rows: usize,
    cols: usize,
) {
    let mut prev_bg: Option<(u8, u8, u8)> = None;
    let mut cur_pos: Option<(usize, usize)> = None;
    let mut any_changed = false;
    let row_bytes = cols * 3;

    for (r, (cur_row, old_row)) in data
        .chunks_exact(row_bytes)
        .zip(prev_rgb.chunks_exact_mut(row_bytes))
        .take(rows)
        .enumerate()
    {
        for (c, (cur_px, old_px)) in cur_row
            .chunks_exact(3)
            .zip(old_row.chunks_exact_mut(3))
            .take(cols)
            .enumerate()
        {
            let cur_rgb = unpack_rgb::<BGR>(cur_px[0], cur_px[1], cur_px[2]);
            let old_rgb = (old_px[0], old_px[1], old_px[2]);

            if !rgb_changed(cur_rgb, old_rgb, COLOR_DIFF_THRESHOLD) {
                continue;
            }

            if !any_changed {
                output.push_str(SYNC_START);
                any_changed = true;
            }

            if cur_pos != Some((r, c)) {
                push_cursor_pos(output, r + 1, c * 2 + 1);
            }

            push_fill_pixel(output, cur_rgb, &mut prev_bg);
            cur_pos = Some((r, c + 1));

            old_px[0] = cur_rgb.0;
            old_px[1] = cur_rgb.1;
            old_px[2] = cur_rgb.2;
        }
    }

    if any_changed {
        output.push_str("\x1b[0m");
        output.push_str(SYNC_END);
    }
}

/// Fast contiguous 3-channel differential loop for `--fill-hd`.
fn diff_fill_hd_contiguous<const BGR: bool>(
    output: &mut String,
    data: &[u8],
    prev_rgb: &mut [u8],
    rows: usize,
    cols: usize,
) {
    let mut prev_fg: Option<(u8, u8, u8)> = None;
    let mut prev_bg: Option<(u8, u8, u8)> = None;
    let mut cur_pos: Option<(usize, usize)> = None;
    let mut any_changed = false;
    let row_bytes = cols * 3;

    let mut r = 0;
    let mut out_r = 0;
    while r < rows {
        let top_start = r * row_bytes;
        let cur_top_row = &data[top_start..top_start + row_bytes];
        let has_bot = r + 1 < rows;

        if has_bot {
            let bot_start = (r + 1) * row_bytes;
            let cur_bot_row = &data[bot_start..bot_start + row_bytes];
            let (old_top_row, old_bot_row) =
                prev_rgb[top_start..bot_start + row_bytes].split_at_mut(row_bytes);

            for c in 0..cols {
                let off = c * 3;
                let top = unpack_rgb::<BGR>(
                    cur_top_row[off],
                    cur_top_row[off + 1],
                    cur_top_row[off + 2],
                );
                let bot = unpack_rgb::<BGR>(
                    cur_bot_row[off],
                    cur_bot_row[off + 1],
                    cur_bot_row[off + 2],
                );
                let old_top = (old_top_row[off], old_top_row[off + 1], old_top_row[off + 2]);
                let old_bot = (old_bot_row[off], old_bot_row[off + 1], old_bot_row[off + 2]);

                if !rgb_changed(top, old_top, COLOR_DIFF_THRESHOLD)
                    && !rgb_changed(bot, old_bot, COLOR_DIFF_THRESHOLD)
                {
                    continue;
                }

                if !any_changed {
                    output.push_str(SYNC_START);
                    any_changed = true;
                }

                if cur_pos != Some((out_r, c)) {
                    push_cursor_pos(output, out_r + 1, c + 1);
                }

                push_fill_hd_cell(output, top, bot, &mut prev_fg, &mut prev_bg);
                cur_pos = Some((out_r, c + 1));

                old_top_row[off] = top.0;
                old_top_row[off + 1] = top.1;
                old_top_row[off + 2] = top.2;
                old_bot_row[off] = bot.0;
                old_bot_row[off + 1] = bot.1;
                old_bot_row[off + 2] = bot.2;
            }
        } else {
            let old_top_row = &mut prev_rgb[top_start..top_start + row_bytes];
            for c in 0..cols {
                let off = c * 3;
                let top = unpack_rgb::<BGR>(
                    cur_top_row[off],
                    cur_top_row[off + 1],
                    cur_top_row[off + 2],
                );
                let old_top = (old_top_row[off], old_top_row[off + 1], old_top_row[off + 2]);

                if !rgb_changed(top, old_top, COLOR_DIFF_THRESHOLD) {
                    continue;
                }

                if !any_changed {
                    output.push_str(SYNC_START);
                    any_changed = true;
                }

                if cur_pos != Some((out_r, c)) {
                    push_cursor_pos(output, out_r + 1, c + 1);
                }

                push_fill_hd_cell(output, top, top, &mut prev_fg, &mut prev_bg);
                cur_pos = Some((out_r, c + 1));

                old_top_row[off] = top.0;
                old_top_row[off + 1] = top.1;
                old_top_row[off + 2] = top.2;
            }
        }

        r += 2;
        out_r += 1;
    }

    if any_changed {
        output.push_str("\x1b[0m");
        output.push_str(SYNC_END);
    }
}

/// Fast contiguous 3-channel differential loop for `--color`.
fn diff_color_contiguous<const BGR: bool>(
    output: &mut String,
    data: &[u8],
    prev_rgb: &mut [u8],
    rows: usize,
    cols: usize,
    charset: &[&str],
    charset_lut: &[usize; 256],
) {
    let mut prev_fg: Option<(u8, u8, u8)> = None;
    let mut cur_pos: Option<(usize, usize)> = None;
    let mut any_changed = false;
    let row_bytes = cols * 3;

    for (r, (cur_row, old_row)) in data
        .chunks_exact(row_bytes)
        .zip(prev_rgb.chunks_exact_mut(row_bytes))
        .take(rows)
        .enumerate()
    {
        for (c, (cur_px, old_px)) in cur_row
            .chunks_exact(3)
            .zip(old_row.chunks_exact_mut(3))
            .take(cols)
            .enumerate()
        {
            let cur_rgb = unpack_rgb::<BGR>(cur_px[0], cur_px[1], cur_px[2]);
            let old_rgb = (old_px[0], old_px[1], old_px[2]);

            let cur_idx = charset_lut[cur_rgb.0.max(cur_rgb.1).max(cur_rgb.2) as usize];
            let old_idx = charset_lut[old_rgb.0.max(old_rgb.1).max(old_rgb.2) as usize];

            if cur_idx == old_idx && !rgb_changed(cur_rgb, old_rgb, COLOR_DIFF_THRESHOLD) {
                continue;
            }

            if !any_changed {
                output.push_str(SYNC_START);
                any_changed = true;
            }

            if cur_pos != Some((r, c)) {
                push_cursor_pos(output, r + 1, c * 2 + 1);
            }

            push_color_pixel(output, cur_rgb, charset, charset_lut, &mut prev_fg);
            cur_pos = Some((r, c + 1));

            old_px[0] = cur_rgb.0;
            old_px[1] = cur_rgb.1;
            old_px[2] = cur_rgb.2;
        }
    }

    if any_changed {
        output.push_str("\x1b[0m");
        output.push_str(SYNC_END);
    }
}

/// Target A: Converts a generic RGB image array into the Grid structure.
/// Returns: List[List[(char, (r, g, b))]]
#[pyfunction]
fn image_to_ascii_rs(
    img_array: PyReadonlyArray3<u8>,
    charset: CharsetInput<'_>,
) -> PyResult<Vec<Vec<(String, (u8, u8, u8))>>> {
    let mut backing = None;
    let slices = extract_charset(&charset, &mut backing)?;
    let chars = slices.as_slice();

    let array = img_array.as_array();
    let shape = array.shape();
    let rows = shape[0];
    let cols = shape[1];
    let channels = shape[2];
    let lut = build_charset_lut(chars.len());

    let mut grid = Vec::with_capacity(rows);

    if let Some(data) = array.as_slice() {
        if channels >= 3 && cols > 0 {
            let row_len = cols * channels;

            for row in data.chunks_exact(row_len).take(rows) {
                let mut row_data = Vec::with_capacity(cols);

                for pixel in row.chunks_exact(channels).take(cols) {
                    let r_val = pixel[0];
                    let g_val = pixel[1];
                    let b_val = pixel[2];
                    let max_val = r_val.max(g_val).max(b_val);
                    let safe_idx = lut[max_val as usize];

                    row_data.push((chars[safe_idx].to_owned(), (r_val, g_val, b_val)));
                }

                grid.push(row_data);
            }

            return Ok(grid);
        }
    }

    // Compatibility path for non-contiguous arrays or arrays with fewer than
    // three channels. This preserves the old out-of-bounds -> zero behavior.
    for r in 0..rows {
        let mut row_data = Vec::with_capacity(cols);

        for c in 0..cols {
            let r_val = *array.get([r, c, 0]).unwrap_or(&0);
            let g_val = *array.get([r, c, 1]).unwrap_or(&0);
            let b_val = *array.get([r, c, 2]).unwrap_or(&0);
            let max_val = r_val.max(g_val).max(b_val);
            let safe_idx = lut[max_val as usize];

            row_data.push((chars[safe_idx].to_owned(), (r_val, g_val, b_val)));
        }

        grid.push(row_data);
    }

    Ok(grid)
}

/// Target B: Renders an entire color frame directly to a single ANSI string
/// with run-length foreground color deduplication and a single reset per line.
#[pyfunction]
#[pyo3(signature = (img_array, charset, bgr=false, sync_wrap=false, write_stdout=false))]
fn render_frame_to_string(
    py: Python,
    img_array: PyReadonlyArray3<u8>,
    charset: CharsetInput<'_>,
    bgr: bool,
    sync_wrap: bool,
    write_stdout: bool,
) -> PyResult<Py<PyString>> {
    let mut backing = None;
    let slices = extract_charset(&charset, &mut backing)?;
    let chars = slices.as_slice();

    let array = img_array.as_array();
    let shape = array.shape();
    let rows = shape[0];
    let cols = shape[1];
    let channels = shape[2];
    let charset_lut = build_charset_lut(chars.len());
    let extra = if sync_wrap { 32 } else { 0 };
    let capacity =
        color_buffer_capacity(rows, cols, max_charset_byte_len(chars)).saturating_add(extra);

    with_reused_output_buffer(py, capacity, write_stdout, |output| {
        if sync_wrap {
            output.push_str(SYNC_START);
            output.push_str(CURSOR_HOME);
        }

        if let Some(data) = array.as_slice() {
            if channels >= 3 {
                if bgr {
                    render_color_contiguous::<true>(
                        output,
                        data,
                        rows,
                        cols,
                        channels,
                        chars,
                        &charset_lut,
                    );
                } else {
                    render_color_contiguous::<false>(
                        output,
                        data,
                        rows,
                        cols,
                        channels,
                        chars,
                        &charset_lut,
                    );
                }
                if sync_wrap {
                    output.push_str(SYNC_END);
                }
                return Ok(());
            }
        }

        for r in 0..rows {
            let mut prev_fg: Option<(u8, u8, u8)> = None;
            for c in 0..cols {
                let rgb = if bgr {
                    read_rgb_strided::<true>(&array, r, c)
                } else {
                    read_rgb_strided::<false>(&array, r, c)
                };
                push_color_pixel(output, rgb, chars, &charset_lut, &mut prev_fg);
            }
            if cols > 0 {
                output.push_str("\x1b[0m\n");
            } else {
                output.push('\n');
            }
        }

        if sync_wrap {
            output.push_str(SYNC_END);
        }

        Ok(())
    })
}

/// Render a contiguous grayscale frame directly to the shared output buffer.
fn render_grayscale_contiguous(
    output: &mut String,
    data: &[u8],
    rows: usize,
    cols: usize,
    channels: usize,
    charset: &[&str],
    charset_lut: &[usize; 256],
) {
    if cols == 0 {
        for _ in 0..rows {
            output.push('\n');
        }
        return;
    }

    let row_len = cols * channels;

    for row in data.chunks_exact(row_len).take(rows) {
        for pixel in row.chunks_exact(channels).take(cols) {
            let max_val = pixel[0].max(pixel[1]).max(pixel[2]);
            let safe_idx = charset_lut[max_val as usize];
            output.push_str(charset[safe_idx]);
            output.push(' ');
        }
        output.push('\n');
    }
}

/// Target C: Renders a grayscale frame directly to a single ASCII string.
#[pyfunction]
#[pyo3(signature = (img_array, charset, sync_wrap=false, write_stdout=false))]
fn render_grayscale_to_string(
    py: Python,
    img_array: PyReadonlyArray3<u8>,
    charset: CharsetInput<'_>,
    sync_wrap: bool,
    write_stdout: bool,
) -> PyResult<Py<PyString>> {
    let mut backing = None;
    let slices = extract_charset(&charset, &mut backing)?;
    let chars = slices.as_slice();

    let array = img_array.as_array();
    let shape = array.shape();
    let rows = shape[0];
    let cols = shape[1];
    let channels = shape[2];
    let charset_lut = build_charset_lut(chars.len());
    let extra = if sync_wrap { 32 } else { 0 };
    let capacity =
        grayscale_buffer_capacity(rows, cols, max_charset_byte_len(chars)).saturating_add(extra);

    with_reused_output_buffer(py, capacity, write_stdout, |output| {
        if sync_wrap {
            output.push_str(SYNC_START);
            output.push_str(CURSOR_HOME);
        }

        if let Some(data) = array.as_slice() {
            if channels >= 3 {
                render_grayscale_contiguous(
                    output,
                    data,
                    rows,
                    cols,
                    channels,
                    chars,
                    &charset_lut,
                );
                if sync_wrap {
                    output.push_str(SYNC_END);
                }
                return Ok(());
            }
        }

        for r in 0..rows {
            for c in 0..cols {
                let c0 = *array.get([r, c, 0]).unwrap_or(&0);
                let c1 = *array.get([r, c, 1]).unwrap_or(&0);
                let c2 = *array.get([r, c, 2]).unwrap_or(&0);

                let max_val = c0.max(c1).max(c2);
                let safe_idx = charset_lut[max_val as usize];
                output.push_str(chars[safe_idx]);
                output.push(' ');
            }
            output.push('\n');
        }

        if sync_wrap {
            output.push_str(SYNC_END);
        }

        Ok(())
    })
}

/// Target D: Renders a solid full-fill frame using 24-bit background ANSI codes.
#[pyfunction]
#[pyo3(signature = (img_array, bgr=false, sync_wrap=false, write_stdout=false))]
fn render_fill_to_string(
    py: Python,
    img_array: PyReadonlyArray3<u8>,
    bgr: bool,
    sync_wrap: bool,
    write_stdout: bool,
) -> PyResult<Py<PyString>> {
    let array = img_array.as_array();
    let shape = array.shape();
    let rows = shape[0];
    let cols = shape[1];
    let channels = shape[2];
    let extra = if sync_wrap { 32 } else { 0 };
    let capacity = fill_buffer_capacity(rows, cols).saturating_add(extra);

    with_reused_output_buffer(py, capacity, write_stdout, |output| {
        if sync_wrap {
            output.push_str(SYNC_START);
            output.push_str(CURSOR_HOME);
        }

        if let Some(data) = array.as_slice() {
            if channels >= 3 {
                if bgr {
                    render_fill_contiguous::<true>(output, data, rows, cols, channels);
                } else {
                    render_fill_contiguous::<false>(output, data, rows, cols, channels);
                }
                if sync_wrap {
                    output.push_str(SYNC_END);
                }
                return Ok(());
            }
        }

        for r in 0..rows {
            let mut prev_bg: Option<(u8, u8, u8)> = None;
            for c in 0..cols {
                let rgb = if bgr {
                    read_rgb_strided::<true>(&array, r, c)
                } else {
                    read_rgb_strided::<false>(&array, r, c)
                };
                push_fill_pixel(output, rgb, &mut prev_bg);
            }
            if cols > 0 {
                output.push_str("\x1b[0m\n");
            } else {
                output.push('\n');
            }
        }

        if sync_wrap {
            output.push_str(SYNC_END);
        }

        Ok(())
    })
}

/// Target E: Renders a high-density full-fill frame using Unicode upper half-blocks (`▀`).
#[pyfunction]
#[pyo3(signature = (img_array, bgr=false, sync_wrap=false, write_stdout=false))]
fn render_fill_hd_to_string(
    py: Python,
    img_array: PyReadonlyArray3<u8>,
    bgr: bool,
    sync_wrap: bool,
    write_stdout: bool,
) -> PyResult<Py<PyString>> {
    let array = img_array.as_array();
    let shape = array.shape();
    let rows = shape[0];
    let cols = shape[1];
    let channels = shape[2];
    let extra = if sync_wrap { 32 } else { 0 };
    let capacity = fill_hd_buffer_capacity(rows, cols).saturating_add(extra);

    with_reused_output_buffer(py, capacity, write_stdout, |output| {
        if sync_wrap {
            output.push_str(SYNC_START);
            output.push_str(CURSOR_HOME);
        }

        if let Some(data) = array.as_slice() {
            if channels >= 3 {
                if bgr {
                    render_fill_hd_contiguous::<true>(output, data, rows, cols, channels);
                } else {
                    render_fill_hd_contiguous::<false>(output, data, rows, cols, channels);
                }
                if sync_wrap {
                    output.push_str(SYNC_END);
                }
                return Ok(());
            }
        }

        let mut r = 0;
        while r < rows {
            let bot_r = if r + 1 < rows { r + 1 } else { r };
            let mut prev_fg: Option<(u8, u8, u8)> = None;
            let mut prev_bg: Option<(u8, u8, u8)> = None;

            for c in 0..cols {
                let (top, bot) = if bgr {
                    (
                        read_rgb_strided::<true>(&array, r, c),
                        read_rgb_strided::<true>(&array, bot_r, c),
                    )
                } else {
                    (
                        read_rgb_strided::<false>(&array, r, c),
                        read_rgb_strided::<false>(&array, bot_r, c),
                    )
                };
                push_fill_hd_cell(output, top, bot, &mut prev_fg, &mut prev_bg);
            }

            if cols > 0 {
                output.push_str("\x1b[0m\n");
            } else {
                output.push('\n');
            }
            r += 2;
        }

        if sync_wrap {
            output.push_str(SYNC_END);
        }

        Ok(())
    })
}

/// Clear stored previous-frame state for differential video renderers.
#[pyfunction]
fn reset_diff_state() {
    PREV_FRAME_STATE.with(|state| {
        let mut s = state.borrow_mut();
        s.rows = 0;
        s.cols = 0;
        s.rgb.clear();
    });
}

/// Differential video renderer for `--fill`: emits a complete synchronized frame
/// on the first frame (or dimension change), and only changed pixel runs on
/// subsequent frames. Returns `""` when no pixels changed beyond the threshold.
#[pyfunction]
#[pyo3(signature = (img_array, bgr=false, write_stdout=false))]
fn render_fill_diff_to_string(
    py: Python,
    img_array: PyReadonlyArray3<u8>,
    bgr: bool,
    write_stdout: bool,
) -> PyResult<Py<PyString>> {
    let array = img_array.as_array();
    let shape = array.shape();
    let rows = shape[0];
    let cols = shape[1];
    let channels = shape[2];
    let contiguous = array.as_slice();
    let capacity = fill_buffer_capacity(rows, cols).saturating_add(32);

    with_reused_output_buffer(py, capacity, write_stdout, |output| {
        PREV_FRAME_STATE.with(|state_cell| {
            let mut state = state_cell.borrow_mut();
            let need_full =
                state.rows != rows || state.cols != cols || state.rgb.len() != rows * cols * 3;

            if need_full {
                output.push_str(SYNC_START);
                output.push_str(CURSOR_HOME);
                if let Some(data) = contiguous {
                    if channels >= 3 {
                        if bgr {
                            render_fill_contiguous::<true>(output, data, rows, cols, channels);
                        } else {
                            render_fill_contiguous::<false>(output, data, rows, cols, channels);
                        }
                    } else {
                        for r in 0..rows {
                            let mut prev_bg = None;
                            for c in 0..cols {
                                let rgb = if bgr {
                                    read_rgb_strided::<true>(&array, r, c)
                                } else {
                                    read_rgb_strided::<false>(&array, r, c)
                                };
                                push_fill_pixel(output, rgb, &mut prev_bg);
                            }
                            if cols > 0 {
                                output.push_str("\x1b[0m\n");
                            } else {
                                output.push('\n');
                            }
                        }
                    }
                } else {
                    for r in 0..rows {
                        let mut prev_bg = None;
                        for c in 0..cols {
                            let rgb = if bgr {
                                read_rgb_strided::<true>(&array, r, c)
                            } else {
                                read_rgb_strided::<false>(&array, r, c)
                            };
                            push_fill_pixel(output, rgb, &mut prev_bg);
                        }
                        if cols > 0 {
                            output.push_str("\x1b[0m\n");
                        } else {
                            output.push('\n');
                        }
                    }
                }
                output.push_str(SYNC_END);
                state.rows = rows;
                state.cols = cols;
                if bgr {
                    store_rgb_frame::<true>(&mut state.rgb, &array, contiguous, rows, cols, channels);
                } else {
                    store_rgb_frame::<false>(&mut state.rgb, &array, contiguous, rows, cols, channels);
                }
                return;
            }

            // Fast contiguous 3-channel path: hoisted outside pixel loops.
            if let Some(data) = contiguous {
                if channels == 3 {
                    if bgr {
                        diff_fill_contiguous::<true>(output, data, &mut state.rgb, rows, cols);
                    } else {
                        diff_fill_contiguous::<false>(output, data, &mut state.rgb, rows, cols);
                    }
                    return;
                }
            }

            // Strided / non-3-channel compatibility fallback.
            let mut prev_bg: Option<(u8, u8, u8)> = None;
            let mut cur_pos: Option<(usize, usize)> = None;
            let mut any_changed = false;

            for r in 0..rows {
                for c in 0..cols {
                    let cur_rgb = if bgr {
                        read_rgb_strided::<true>(&array, r, c)
                    } else {
                        read_rgb_strided::<false>(&array, r, c)
                    };
                    let prev_idx = (r * cols + c) * 3;
                    let old_rgb = (
                        state.rgb[prev_idx],
                        state.rgb[prev_idx + 1],
                        state.rgb[prev_idx + 2],
                    );

                    if !rgb_changed(cur_rgb, old_rgb, COLOR_DIFF_THRESHOLD) {
                        continue;
                    }

                    if !any_changed {
                        output.push_str(SYNC_START);
                        any_changed = true;
                    }

                    if cur_pos != Some((r, c)) {
                        push_cursor_pos(output, r + 1, c * 2 + 1);
                    }

                    push_fill_pixel(output, cur_rgb, &mut prev_bg);
                    cur_pos = Some((r, c + 1));

                    state.rgb[prev_idx] = cur_rgb.0;
                    state.rgb[prev_idx + 1] = cur_rgb.1;
                    state.rgb[prev_idx + 2] = cur_rgb.2;
                }
            }

            if any_changed {
                output.push_str("\x1b[0m");
                output.push_str(SYNC_END);
            }
        });

        Ok(())
    })
}

/// Differential video renderer for `--fill-hd`: emits a complete synchronized
/// half-block frame on the first frame (or dimension change), and only changed
/// `(top, bottom)` cell pairs on subsequent frames. Returns `""` when unchanged.
#[pyfunction]
#[pyo3(signature = (img_array, bgr=false, write_stdout=false))]
fn render_fill_hd_diff_to_string(
    py: Python,
    img_array: PyReadonlyArray3<u8>,
    bgr: bool,
    write_stdout: bool,
) -> PyResult<Py<PyString>> {
    let array = img_array.as_array();
    let shape = array.shape();
    let rows = shape[0];
    let cols = shape[1];
    let channels = shape[2];
    let contiguous = array.as_slice();
    let capacity = fill_hd_buffer_capacity(rows, cols).saturating_add(32);

    with_reused_output_buffer(py, capacity, write_stdout, |output| {
        PREV_FRAME_STATE.with(|state_cell| {
            let mut state = state_cell.borrow_mut();
            let need_full =
                state.rows != rows || state.cols != cols || state.rgb.len() != rows * cols * 3;

            if need_full {
                output.push_str(SYNC_START);
                output.push_str(CURSOR_HOME);
                if let Some(data) = contiguous {
                    if channels >= 3 {
                        if bgr {
                            render_fill_hd_contiguous::<true>(output, data, rows, cols, channels);
                        } else {
                            render_fill_hd_contiguous::<false>(output, data, rows, cols, channels);
                        }
                    } else {
                        let mut r = 0;
                        while r < rows {
                            let bot_r = if r + 1 < rows { r + 1 } else { r };
                            let mut prev_fg = None;
                            let mut prev_bg = None;
                            for c in 0..cols {
                                let (top, bot) = if bgr {
                                    (
                                        read_rgb_strided::<true>(&array, r, c),
                                        read_rgb_strided::<true>(&array, bot_r, c),
                                    )
                                } else {
                                    (
                                        read_rgb_strided::<false>(&array, r, c),
                                        read_rgb_strided::<false>(&array, bot_r, c),
                                    )
                                };
                                push_fill_hd_cell(output, top, bot, &mut prev_fg, &mut prev_bg);
                            }
                            if cols > 0 {
                                output.push_str("\x1b[0m\n");
                            } else {
                                output.push('\n');
                            }
                            r += 2;
                        }
                    }
                } else {
                    let mut r = 0;
                    while r < rows {
                        let bot_r = if r + 1 < rows { r + 1 } else { r };
                        let mut prev_fg = None;
                        let mut prev_bg = None;
                        for c in 0..cols {
                            let (top, bot) = if bgr {
                                (
                                    read_rgb_strided::<true>(&array, r, c),
                                    read_rgb_strided::<true>(&array, bot_r, c),
                                )
                            } else {
                                (
                                    read_rgb_strided::<false>(&array, r, c),
                                    read_rgb_strided::<false>(&array, bot_r, c),
                                )
                            };
                            push_fill_hd_cell(output, top, bot, &mut prev_fg, &mut prev_bg);
                        }
                        if cols > 0 {
                            output.push_str("\x1b[0m\n");
                        } else {
                            output.push('\n');
                        }
                        r += 2;
                    }
                }
                output.push_str(SYNC_END);
                state.rows = rows;
                state.cols = cols;
                if bgr {
                    store_rgb_frame::<true>(&mut state.rgb, &array, contiguous, rows, cols, channels);
                } else {
                    store_rgb_frame::<false>(&mut state.rgb, &array, contiguous, rows, cols, channels);
                }
                return;
            }

            // Fast contiguous 3-channel path: hoisted outside pixel loops.
            if let Some(data) = contiguous {
                if channels == 3 {
                    if bgr {
                        diff_fill_hd_contiguous::<true>(output, data, &mut state.rgb, rows, cols);
                    } else {
                        diff_fill_hd_contiguous::<false>(output, data, &mut state.rgb, rows, cols);
                    }
                    return;
                }
            }

            // Strided / non-3-channel compatibility fallback.
            let mut prev_fg: Option<(u8, u8, u8)> = None;
            let mut prev_bg: Option<(u8, u8, u8)> = None;
            let mut cur_pos: Option<(usize, usize)> = None;
            let mut any_changed = false;

            let mut r = 0;
            let mut out_r = 0;
            while r < rows {
                let bot_r = if r + 1 < rows { r + 1 } else { r };
                for c in 0..cols {
                    let (top, bot) = if bgr {
                        (
                            read_rgb_strided::<true>(&array, r, c),
                            read_rgb_strided::<true>(&array, bot_r, c),
                        )
                    } else {
                        (
                            read_rgb_strided::<false>(&array, r, c),
                            read_rgb_strided::<false>(&array, bot_r, c),
                        )
                    };

                    let top_idx = (r * cols + c) * 3;
                    let bot_idx = (bot_r * cols + c) * 3;
                    let old_top = (
                        state.rgb[top_idx],
                        state.rgb[top_idx + 1],
                        state.rgb[top_idx + 2],
                    );
                    let old_bot = (
                        state.rgb[bot_idx],
                        state.rgb[bot_idx + 1],
                        state.rgb[bot_idx + 2],
                    );

                    if !rgb_changed(top, old_top, COLOR_DIFF_THRESHOLD)
                        && !rgb_changed(bot, old_bot, COLOR_DIFF_THRESHOLD)
                    {
                        continue;
                    }

                    if !any_changed {
                        output.push_str(SYNC_START);
                        any_changed = true;
                    }

                    if cur_pos != Some((out_r, c)) {
                        push_cursor_pos(output, out_r + 1, c + 1);
                    }

                    push_fill_hd_cell(output, top, bot, &mut prev_fg, &mut prev_bg);
                    cur_pos = Some((out_r, c + 1));

                    state.rgb[top_idx] = top.0;
                    state.rgb[top_idx + 1] = top.1;
                    state.rgb[top_idx + 2] = top.2;
                    state.rgb[bot_idx] = bot.0;
                    state.rgb[bot_idx + 1] = bot.1;
                    state.rgb[bot_idx + 2] = bot.2;
                }
                r += 2;
                out_r += 1;
            }

            if any_changed {
                output.push_str("\x1b[0m");
                output.push_str(SYNC_END);
            }
        });

        Ok(())
    })
}

/// Differential video renderer for `--color`: emits a complete synchronized
/// color ASCII frame on the first frame (or dimension change), and only changed
/// pixel runs on subsequent frames. Returns `""` when unchanged.
#[pyfunction]
#[pyo3(signature = (img_array, charset, bgr=false, write_stdout=false))]
fn render_color_diff_to_string(
    py: Python,
    img_array: PyReadonlyArray3<u8>,
    charset: CharsetInput<'_>,
    bgr: bool,
    write_stdout: bool,
) -> PyResult<Py<PyString>> {
    let mut backing = None;
    let slices = extract_charset(&charset, &mut backing)?;
    let chars = slices.as_slice();

    let array = img_array.as_array();
    let shape = array.shape();
    let rows = shape[0];
    let cols = shape[1];
    let channels = shape[2];
    let contiguous = array.as_slice();
    let charset_lut = build_charset_lut(chars.len());
    let capacity =
        color_buffer_capacity(rows, cols, max_charset_byte_len(chars)).saturating_add(32);

    with_reused_output_buffer(py, capacity, write_stdout, |output| {
        PREV_FRAME_STATE.with(|state_cell| {
            let mut state = state_cell.borrow_mut();
            let need_full =
                state.rows != rows || state.cols != cols || state.rgb.len() != rows * cols * 3;

            if need_full {
                output.push_str(SYNC_START);
                output.push_str(CURSOR_HOME);
                if let Some(data) = contiguous {
                    if channels >= 3 {
                        if bgr {
                            render_color_contiguous::<true>(
                                output,
                                data,
                                rows,
                                cols,
                                channels,
                                chars,
                                &charset_lut,
                            );
                        } else {
                            render_color_contiguous::<false>(
                                output,
                                data,
                                rows,
                                cols,
                                channels,
                                chars,
                                &charset_lut,
                            );
                        }
                    } else {
                        for r in 0..rows {
                            let mut prev_fg = None;
                            for c in 0..cols {
                                let rgb = if bgr {
                                    read_rgb_strided::<true>(&array, r, c)
                                } else {
                                    read_rgb_strided::<false>(&array, r, c)
                                };
                                push_color_pixel(output, rgb, chars, &charset_lut, &mut prev_fg);
                            }
                            if cols > 0 {
                                output.push_str("\x1b[0m\n");
                            } else {
                                output.push('\n');
                            }
                        }
                    }
                } else {
                    for r in 0..rows {
                        let mut prev_fg = None;
                        for c in 0..cols {
                            let rgb = if bgr {
                                read_rgb_strided::<true>(&array, r, c)
                            } else {
                                read_rgb_strided::<false>(&array, r, c)
                            };
                            push_color_pixel(output, rgb, chars, &charset_lut, &mut prev_fg);
                        }
                        if cols > 0 {
                            output.push_str("\x1b[0m\n");
                        } else {
                            output.push('\n');
                        }
                    }
                }
                output.push_str(SYNC_END);
                state.rows = rows;
                state.cols = cols;
                if bgr {
                    store_rgb_frame::<true>(&mut state.rgb, &array, contiguous, rows, cols, channels);
                } else {
                    store_rgb_frame::<false>(&mut state.rgb, &array, contiguous, rows, cols, channels);
                }
                return;
            }

            if let Some(data) = contiguous {
                if channels == 3 {
                    if bgr {
                        diff_color_contiguous::<true>(
                            output,
                            data,
                            &mut state.rgb,
                            rows,
                            cols,
                            chars,
                            &charset_lut,
                        );
                    } else {
                        diff_color_contiguous::<false>(
                            output,
                            data,
                            &mut state.rgb,
                            rows,
                            cols,
                            chars,
                            &charset_lut,
                        );
                    }
                    return;
                }
            }

            let mut prev_fg: Option<(u8, u8, u8)> = None;
            let mut cur_pos: Option<(usize, usize)> = None;
            let mut any_changed = false;

            for r in 0..rows {
                for c in 0..cols {
                    let cur_rgb = if bgr {
                        read_rgb_strided::<true>(&array, r, c)
                    } else {
                        read_rgb_strided::<false>(&array, r, c)
                    };
                    let prev_idx = (r * cols + c) * 3;
                    let old_rgb = (
                        state.rgb[prev_idx],
                        state.rgb[prev_idx + 1],
                        state.rgb[prev_idx + 2],
                    );

                    let cur_idx = charset_lut[cur_rgb.0.max(cur_rgb.1).max(cur_rgb.2) as usize];
                    let old_idx = charset_lut[old_rgb.0.max(old_rgb.1).max(old_rgb.2) as usize];

                    if cur_idx == old_idx && !rgb_changed(cur_rgb, old_rgb, COLOR_DIFF_THRESHOLD) {
                        continue;
                    }

                    if !any_changed {
                        output.push_str(SYNC_START);
                        any_changed = true;
                    }

                    if cur_pos != Some((r, c)) {
                        push_cursor_pos(output, r + 1, c * 2 + 1);
                    }

                    push_color_pixel(output, cur_rgb, chars, &charset_lut, &mut prev_fg);
                    cur_pos = Some((r, c + 1));

                    state.rgb[prev_idx] = cur_rgb.0;
                    state.rgb[prev_idx + 1] = cur_rgb.1;
                    state.rgb[prev_idx + 2] = cur_rgb.2;
                }
            }

            if any_changed {
                output.push_str("\x1b[0m");
                output.push_str(SYNC_END);
            }
        });

        Ok(())
    })
}

/// Target F: Run-length-encoded HTML generator for `--fill` and `--fill-hd`.
#[pyfunction]
#[pyo3(signature = (img_array, hd=false))]
fn render_fill_html_to_string(
    py: Python,
    img_array: PyReadonlyArray3<u8>,
    hd: bool,
) -> PyResult<Py<PyString>> {
    let array = img_array.as_array();
    let shape = array.shape();
    let rows = shape[0];
    let cols = shape[1];
    let channels = shape[2];
    let contiguous = array.as_slice();

    let est_rows = if hd { rows.div_ceil(2) } else { rows };
    let capacity = est_rows.saturating_mul(cols.saturating_mul(48).saturating_add(16)) + 256;

    with_reused_output_buffer(py, capacity, false, |output| {
        output.push_str("<!DOCTYPE html>\n");
        output.push_str("<html><head><meta charset=\"utf-8\"><style>\n");
        output.push_str("body { background-color: #000; color: #fff; font-family: monospace; white-space: pre; line-height: 1.0; margin: 0; }\n");
        output.push_str("</style></head><body>\n");

        let read_px = |r: usize, c: usize| -> (u8, u8, u8) {
            if let Some(data) = contiguous {
                if channels >= 3 {
                    let base = (r * cols + c) * channels;
                    return (data[base], data[base + 1], data[base + 2]);
                }
            }
            read_rgb_strided::<false>(&array, r, c)
        };

        if !hd {
            for r in 0..rows {
                let mut c = 0;
                while c < cols {
                    let rgb = read_px(r, c);
                    let mut run = 1;
                    while c + run < cols && read_px(r, c + run) == rgb {
                        run += 1;
                    }
                    output.push_str("<span style=\"background-color: rgb(");
                    push_rgb_commas(output, rgb.0, rgb.1, rgb.2);
                    output.push_str(")\">");
                    for _ in 0..run {
                        output.push_str("  ");
                    }
                    output.push_str("</span>");
                    c += run;
                }
                output.push('\n');
            }
        } else {
            let mut r = 0;
            while r < rows {
                let bot_r = if r + 1 < rows { r + 1 } else { r };
                let mut c = 0;
                while c < cols {
                    let top = read_px(r, c);
                    let bot = read_px(bot_r, c);
                    let mut run = 1;
                    while c + run < cols
                        && read_px(r, c + run) == top
                        && read_px(bot_r, c + run) == bot
                    {
                        run += 1;
                    }
                    if top == bot {
                        output.push_str("<span style=\"background-color: rgb(");
                        push_rgb_commas(output, top.0, top.1, top.2);
                        output.push_str(")\">");
                        for _ in 0..run {
                            output.push(' ');
                        }
                        output.push_str("</span>");
                    } else {
                        output.push_str("<span style=\"color: rgb(");
                        push_rgb_commas(output, top.0, top.1, top.2);
                        output.push_str("); background-color: rgb(");
                        push_rgb_commas(output, bot.0, bot.1, bot.2);
                        output.push_str(")\">");
                        for _ in 0..run {
                            output.push('▀');
                        }
                        output.push_str("</span>");
                    }
                    c += run;
                }
                output.push('\n');
                r += 2;
            }
        }

        output.push_str("</body></html>");
        Ok(())
    })
}

#[pymodule]
fn ascii_art_rs(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(image_to_ascii_rs, m)?)?;
    m.add_function(wrap_pyfunction!(render_frame_to_string, m)?)?;
    m.add_function(wrap_pyfunction!(render_grayscale_to_string, m)?)?;
    m.add_function(wrap_pyfunction!(render_fill_to_string, m)?)?;
    m.add_function(wrap_pyfunction!(render_fill_hd_to_string, m)?)?;
    m.add_function(wrap_pyfunction!(render_fill_diff_to_string, m)?)?;
    m.add_function(wrap_pyfunction!(render_fill_hd_diff_to_string, m)?)?;
    m.add_function(wrap_pyfunction!(render_color_diff_to_string, m)?)?;
    m.add_function(wrap_pyfunction!(render_fill_html_to_string, m)?)?;
    m.add_function(wrap_pyfunction!(reset_diff_state, m)?)?;
    Ok(())
}
