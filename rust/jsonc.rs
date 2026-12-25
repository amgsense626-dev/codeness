use serde_json::Value;

pub(crate) fn parse_config_jsonc(input: &str) -> Option<Value> {
    if input.is_empty() {
        return None;
    }
    serde_json::from_str(&strip_trailing_commas(&strip_comments(
        input.strip_prefix('\u{feff}').unwrap_or(input),
    )))
    .ok()
}

fn string_end(input: &str, start: usize) -> usize {
    let bytes = input.as_bytes();
    let mut index = start + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return index + 1,
            _ => index += 1,
        }
    }
    bytes.len()
}

fn line_comment_end(input: &str, start: usize) -> usize {
    let bytes = input.as_bytes();
    match bytes[start..]
        .iter()
        .copied()
        .position(|byte| matches!(byte, b'\r' | b'\n'))
    {
        Some(offset) => {
            let terminator = start + offset;
            if bytes[terminator] == b'\r' && bytes.get(terminator + 1) == Some(&b'\n') {
                terminator + 2
            } else {
                terminator + 1
            }
        }
        None => input.len(),
    }
}

fn block_comment_end(input: &str, start: usize) -> usize {
    match input[start + 2..].find("*/") {
        Some(offset) => start + 2 + offset + 2,
        None => input.len(),
    }
}

fn strip_comments(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = String::with_capacity(input.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => {
                let end = string_end(input, index);
                output.push_str(&input[index..end]);
                index = end;
            }
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                index = line_comment_end(input, index);
                output.push('\n');
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index = block_comment_end(input, index);
                output.push(' ');
            }
            _ => {
                let character = input[index..]
                    .chars()
                    .next()
                    .expect("index is a char boundary");
                output.push(character);
                index += character.len_utf8();
            }
        }
    }
    output
}

fn strip_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = String::with_capacity(input.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'"' {
            let end = string_end(input, index);
            output.push_str(&input[index..end]);
            index = end;
            continue;
        }
        if bytes[index] == b',' {
            let mut next = index + 1;
            while next < bytes.len() && bytes[next].is_ascii_whitespace() {
                next += 1;
            }
            if next < bytes.len() && (bytes[next] == b']' || bytes[next] == b'}') {
                index += 1;
                continue;
            }
        }
        let character = input[index..]
            .chars()
            .next()
            .expect("index is a char boundary");
        output.push(character);
        index += character.len_utf8();
    }
    output
}
