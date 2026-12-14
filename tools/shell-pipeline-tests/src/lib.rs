#![cfg(test)]
#[path = "../../../abi/shell_pipeline.rs"]
mod shell_pipeline;

use shell_pipeline::{MAX_COMMANDS, SplitError, split};

#[test]
fn splits_unquoted_separators_and_trims_whitespace() {
    let input = b"  producer arg  |  filter  | consumer ";
    let mut segments = [(0, 0); MAX_COMMANDS];
    assert_eq!(split(input, &mut segments), Ok(3));
    assert_eq!(&input[segments[0].0..segments[0].1], b"producer arg");
    assert_eq!(&input[segments[1].0..segments[1].1], b"filter");
    assert_eq!(&input[segments[2].0..segments[2].1], b"consumer");
}

#[test]
fn ignores_pipe_characters_inside_quotes() {
    let input = b"echo 'left|right' | cat";
    let mut segments = [(0, 0); MAX_COMMANDS];
    assert_eq!(split(input, &mut segments), Ok(2));
    assert_eq!(&input[segments[0].0..segments[0].1], b"echo 'left|right'");
    assert_eq!(&input[segments[1].0..segments[1].1], b"cat");
}

#[test]
fn rejects_empty_stages_and_unmatched_quotes() {
    let mut segments = [(0, 0); MAX_COMMANDS];
    assert_eq!(
        split(b"echo | | cat", &mut segments),
        Err(SplitError::EmptyCommand)
    );
    assert_eq!(
        split(b"echo 'unfinished | cat", &mut segments),
        Err(SplitError::UnmatchedQuote)
    );
    assert_eq!(
        split(b"| cat", &mut segments),
        Err(SplitError::EmptyCommand)
    );
}

#[test]
fn enforces_the_four_stage_limit() {
    let mut segments = [(0, 0); MAX_COMMANDS];
    assert_eq!(split(b"a|b|c|d", &mut segments), Ok(4));
    assert_eq!(
        split(b"a|b|c|d|e", &mut segments),
        Err(SplitError::TooManyCommands)
    );
}

#[test]
fn accepts_a_single_command_without_a_separator() {
    let input = b"echo hello";
    let mut segments = [(0, 0); MAX_COMMANDS];
    assert_eq!(split(input, &mut segments), Ok(1));
    assert_eq!(&input[segments[0].0..segments[0].1], input);
}

#[test]
fn recognizes_only_one_trailing_unquoted_background_operator() {
    use shell_pipeline::split_background;

    assert_eq!(split_background(b"test quick &"), Ok((10, true)));
    assert_eq!(split_background(b"test quick   "), Ok((10, false)));
    assert_eq!(split_background(b"echo 'left&right'"), Ok((17, false)));
    assert_eq!(split_background(b"echo \"left&right\" &"), Ok((17, true)));
    assert_eq!(
        split_background(b"test quick &&"),
        Err(SplitError::InvalidBackgroundOperator)
    );
    assert_eq!(split_background(b"&"), Err(SplitError::EmptyCommand));
    assert_eq!(
        split_background(b"echo 'unfinished &"),
        Err(SplitError::UnmatchedQuote)
    );
}
