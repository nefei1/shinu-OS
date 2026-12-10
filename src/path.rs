//! Allocation-free normalization of process-relative filesystem paths.

pub const MAX_PATH_LENGTH: usize = 255;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathError {
    InvalidPath,
    NameTooLong,
    InvalidBase,
}

/// Converts a path into a canonical absolute path without performing I/O.
///
/// The output excludes a trailing NUL. The caller owns the output buffer.
pub fn normalize(
    base: &[u8],
    input: &[u8],
    output: &mut [u8; MAX_PATH_LENGTH + 1],
) -> Result<usize, PathError> {
    if input.is_empty() || input.contains(&0) {
        return Err(PathError::InvalidPath);
    }
    if input.len() > MAX_PATH_LENGTH {
        return Err(PathError::NameTooLong);
    }
    if base.is_empty() || base.len() > MAX_PATH_LENGTH || base[0] != b'/' || base.contains(&0) {
        return Err(PathError::InvalidBase);
    }
    if base != b"/"
        && (base[1..].starts_with(b"/")
            || base.ends_with(b"/")
            || base.windows(2).any(|pair| pair == b"//")
            || base[1..]
                .split(|byte| *byte == b'/')
                .any(|component| component.is_empty() || component == b"." || component == b".."))
    {
        return Err(PathError::InvalidBase);
    }

    // Keep component slices until all ".." entries have been processed. This
    // avoids rejecting a path whose temporary prefix is long but whose final
    // normalized result fits the fixed output buffer.
    let mut components: [&[u8]; MAX_PATH_LENGTH + 1] = [&[]; MAX_PATH_LENGTH + 1];
    let mut component_count = 0usize;

    if input[0] != b'/' {
        collect_components(base, &mut components, &mut component_count)?;
    }
    collect_components(input, &mut components, &mut component_count)?;

    let mut length = 1usize;
    for component in &components[..component_count] {
        if length > 1 {
            length = length.checked_add(1).ok_or(PathError::NameTooLong)?;
        }
        length = length
            .checked_add(component.len())
            .ok_or(PathError::NameTooLong)?;
        if length > MAX_PATH_LENGTH {
            return Err(PathError::NameTooLong);
        }
    }

    output[0] = b'/';
    let mut cursor = 1usize;
    for component in &components[..component_count] {
        if cursor > 1 {
            output[cursor] = b'/';
            cursor += 1;
        }
        let end = cursor + component.len();
        output[cursor..end].copy_from_slice(component);
        cursor = end;
    }

    Ok(length)
}

fn collect_components<'a>(
    source: &'a [u8],
    components: &mut [&'a [u8]; MAX_PATH_LENGTH + 1],
    component_count: &mut usize,
) -> Result<(), PathError> {
    let mut cursor = 0usize;
    while cursor < source.len() {
        while cursor < source.len() && source[cursor] == b'/' {
            cursor += 1;
        }
        let start = cursor;
        while cursor < source.len() && source[cursor] != b'/' {
            cursor += 1;
        }
        let component = &source[start..cursor];
        if component.is_empty() || component == b"." {
            continue;
        }
        if component == b".." {
            *component_count = component_count.saturating_sub(1);
            continue;
        }

        if *component_count == components.len() {
            return Err(PathError::NameTooLong);
        }
        components[*component_count] = component;
        *component_count += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{MAX_PATH_LENGTH, PathError, normalize};
    use alloc::vec::Vec;

    fn resolve(base: &[u8], input: &[u8]) -> Result<Vec<u8>, PathError> {
        let mut output = [0u8; MAX_PATH_LENGTH + 1];
        let length = normalize(base, input, &mut output)?;
        Ok(output[..length].to_vec())
    }

    #[test]
    fn canonicalizes_relative_and_absolute_paths() {
        assert_eq!(resolve(b"/", b"."), Ok(b"/".to_vec()));
        assert_eq!(resolve(b"/", b"./"), Ok(b"/".to_vec()));
        assert_eq!(resolve(b"/work", b"a/b"), Ok(b"/work/a/b".to_vec()));
        assert_eq!(resolve(b"/work", b"a//b"), Ok(b"/work/a/b".to_vec()));
        assert_eq!(resolve(b"/work", b"a/./b"), Ok(b"/work/a/b".to_vec()));
        assert_eq!(
            resolve(b"/work", b"r\xC3\xA9sum\xC3\xA9"),
            Ok(b"/work/r\xC3\xA9sum\xC3\xA9".to_vec())
        );
        assert_eq!(resolve(b"/work", b"a/c/../b"), Ok(b"/work/a/b".to_vec()));
        assert_eq!(resolve(b"/work/sub", b"../x"), Ok(b"/work/x".to_vec()));
        assert_eq!(resolve(b"/work", b"../../x"), Ok(b"/x".to_vec()));
        assert_eq!(
            resolve(b"/work", b"/absolute/../target"),
            Ok(b"/target".to_vec())
        );
    }

    #[test]
    fn rejects_empty_nul_and_overlong_paths() {
        assert_eq!(resolve(b"/", b""), Err(PathError::InvalidPath));
        assert_eq!(resolve(b"/", b"a\0b"), Err(PathError::InvalidPath));
        assert_eq!(resolve(b"relative", b"x"), Err(PathError::InvalidBase));
        assert_eq!(resolve(b"/a/../b", b"x"), Err(PathError::InvalidBase));

        let long = [b'a'; MAX_PATH_LENGTH];
        assert_eq!(resolve(b"/x", &long), Err(PathError::NameTooLong));

        let mut maximum_base = [b'a'; MAX_PATH_LENGTH];
        maximum_base[0] = b'/';
        assert_eq!(resolve(&maximum_base, b"a/.."), Ok(maximum_base.to_vec()));
    }
}
