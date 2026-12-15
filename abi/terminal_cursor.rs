pub fn needs_wrap(cursor_x: usize, width: usize, cell_width: usize) -> bool {
    cursor_x.saturating_add(cell_width) > width
}

pub fn next_line(cursor_y: usize, line_start_x: usize, cell_height: usize) -> (usize, usize) {
    (line_start_x, cursor_y.saturating_add(cell_height))
}

pub fn backspace_position(
    cursor_x: usize,
    cursor_y: usize,
    width: usize,
    line_start_x: usize,
    cell_width: usize,
    first_line_y: usize,
    cell_height: usize,
) -> Option<(usize, usize)> {
    if cursor_x >= line_start_x.saturating_add(cell_width) {
        Some((cursor_x - cell_width, cursor_y))
    } else if cursor_y >= first_line_y.saturating_add(cell_height) {
        Some((width.saturating_sub(cell_width), cursor_y - cell_height))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redraw_clears_wrapped_input_without_erasing_the_prompt() {
        const WIDTH: usize = 80;
        const LINE_START_X: usize = 8;
        const CELL_WIDTH: usize = 8;
        const CELL_HEIGHT: usize = 1;
        const FIRST_LINE_Y: usize = 0;
        const COLUMNS: usize = (WIDTH - LINE_START_X) / CELL_WIDTH;
        const ROWS: usize = 4;
        const LONG_INPUT: &[u8] = b"abcdefghijklmnopqrst";

        let mut screen = [[b' '; COLUMNS]; ROWS];
        let mut cursor_x = LINE_START_X;
        let mut cursor_y = FIRST_LINE_Y;
        let prompt = b"sh> ";
        for &character in prompt {
            if needs_wrap(cursor_x, WIDTH, CELL_WIDTH) {
                (cursor_x, cursor_y) = next_line(cursor_y, LINE_START_X, CELL_HEIGHT);
            }
            screen[cursor_y][(cursor_x - LINE_START_X) / CELL_WIDTH] = character;
            cursor_x += CELL_WIDTH;
        }
        let prompt_cursor = (cursor_x, cursor_y);

        let mut input_positions = [(0usize, 0usize); LONG_INPUT.len()];
        for (index, &character) in LONG_INPUT.iter().enumerate() {
            if needs_wrap(cursor_x, WIDTH, CELL_WIDTH) {
                (cursor_x, cursor_y) = next_line(cursor_y, LINE_START_X, CELL_HEIGHT);
            }
            let column = (cursor_x - LINE_START_X) / CELL_WIDTH;
            screen[cursor_y][column] = character;
            input_positions[index] = (cursor_x, cursor_y);
            cursor_x += CELL_WIDTH;
        }
        assert!(cursor_y > FIRST_LINE_Y + CELL_HEIGHT);

        for _ in 0..LONG_INPUT.len() {
            let (x, y) = backspace_position(
                cursor_x,
                cursor_y,
                WIDTH,
                LINE_START_X,
                CELL_WIDTH,
                FIRST_LINE_Y,
                CELL_HEIGHT,
            )
            .expect("each input character has a cell to erase");
            screen[y][(x - LINE_START_X) / CELL_WIDTH] = b' ';
            cursor_x = x;
            cursor_y = y;
        }

        assert_eq!((cursor_x, cursor_y), prompt_cursor);
        for (index, &character) in prompt.iter().enumerate() {
            assert_eq!(screen[FIRST_LINE_Y][index], character);
        }
        for (x, y) in input_positions {
            assert_eq!(screen[y][(x - LINE_START_X) / CELL_WIDTH], b' ');
        }
    }

    #[test]
    fn exact_width_input_wraps_only_before_the_next_character() {
        assert!(!needs_wrap(72, 80, 8));
        assert!(needs_wrap(80, 80, 8));
    }
}
