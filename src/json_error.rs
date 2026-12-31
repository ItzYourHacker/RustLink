const CONTEXT: usize = 10;

struct Scanner<'a> {
    units: &'a [u16],
    at: usize,
}

type Scan = Result<(), String>;

pub fn describe(text: &str) -> Option<String> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut scanner = Scanner { units: &units, at: 0 };
    scanner.document().err()
}

fn unit(c: char) -> u16 {
    c as u16
}

impl Scanner<'_> {
    fn peek(&self) -> Option<u16> {
        self.units.get(self.at).copied()
    }

    fn is(&self, c: char) -> bool {
        self.peek() == Some(unit(c))
    }

    fn is_digit(&self) -> bool {
        self.peek().is_some_and(|c| (0x30..=0x39).contains(&c))
    }

    fn skip_space(&mut self) {
        while self.peek().is_some_and(|c| matches!(c, 0x20 | 0x09 | 0x0a | 0x0d)) {
            self.at += 1;
        }
    }

    fn eat(&mut self, c: char) -> bool {
        self.skip_space();
        let found = self.is(c);
        if found {
            self.at += 1;
        }
        found
    }

    fn located(&self, message: &str) -> String {
        let mut line = 1;
        let mut line_start = 0;
        let before = &self.units[..self.at.min(self.units.len())];
        for (index, c) in before.iter().enumerate() {
            let followed_by_feed = self.units.get(index + 1) == Some(&0x0a) && index + 1 < self.at;
            if *c == 0x0a || (*c == 0x0d && !followed_by_feed) {
                line += 1;
                line_start = index + 1;
            }
        }
        let column = 1 + self.at - line_start;
        format!("{message} in JSON at position {} (line {line} column {column})", self.at)
    }

    fn fail<T>(&self, message: &str) -> Result<T, String> {
        Err(self.located(message))
    }

    fn unexpected<T>(&self) -> Result<T, String> {
        let Some(c) = self.peek() else {
            return Err(String::from("Unexpected end of JSON input"));
        };
        if self.is_digit() || self.is('-') {
            return self.fail("Unexpected number");
        }
        if self.is('"') {
            return self.fail("Unexpected string");
        }
        let whole = String::from_utf16_lossy(self.units);
        if matches!(whole.as_str(), "NaN" | "Infinity" | "undefined" | "[object Object]") {
            return Err(format!("\"{whole}\" is not valid JSON"));
        }
        let token = String::from_utf16_lossy(&[c]);
        let length = self.units.len();
        let part = |from: usize, to: usize| String::from_utf16_lossy(&self.units[from..to]);
        Err(if length <= CONTEXT * 2 {
            format!("Unexpected token '{token}', \"{whole}\" is not valid JSON")
        } else if self.at < CONTEXT {
            let context = part(0, self.at + CONTEXT);
            format!("Unexpected token '{token}', \"{context}\"... is not valid JSON")
        } else if self.at < length - CONTEXT {
            let context = part(self.at - CONTEXT, self.at + CONTEXT);
            format!("Unexpected token '{token}', ...\"{context}\"... is not valid JSON")
        } else {
            let context = part(self.at - CONTEXT, length);
            format!("Unexpected token '{token}', ...\"{context}\" is not valid JSON")
        })
    }

    fn document(&mut self) -> Scan {
        let mut open = Vec::new();
        loop {
            self.skip_space();
            let closed = match self.peek() {
                Some(c) if c == unit('{') => {
                    self.at += 1;
                    if self.eat('}') {
                        true
                    } else {
                        self.key("Expected property name or '}'")?;
                        open.push('{');
                        false
                    }
                }
                Some(c) if c == unit('[') => {
                    self.at += 1;
                    if self.eat(']') {
                        true
                    } else {
                        open.push('[');
                        false
                    }
                }
                Some(c) if c == unit('"') => {
                    self.at += 1;
                    self.string()?;
                    true
                }
                Some(c) if c == unit('t') => self.literal("true")?,
                Some(c) if c == unit('f') => self.literal("false")?,
                Some(c) if c == unit('n') => self.literal("null")?,
                Some(_) if self.is_digit() || self.is('-') => {
                    self.number()?;
                    true
                }
                _ => return self.unexpected(),
            };
            if closed && self.close(&mut open)? {
                return Ok(());
            }
        }
    }

    fn close(&mut self, open: &mut Vec<char>) -> Result<bool, String> {
        while let Some(container) = open.last() {
            let more = self.eat(',');
            if *container == '{' {
                if more {
                    self.key("Expected double-quoted property name")?;
                    return Ok(false);
                }
                if !self.eat('}') {
                    return self.fail("Expected ',' or '}' after property value");
                }
            } else {
                if more {
                    return Ok(false);
                }
                if !self.eat(']') {
                    return self.fail("Expected ',' or ']' after array element");
                }
            }
            open.pop();
        }
        self.skip_space();
        if self.peek().is_some() {
            let message = self.located("Unexpected non-whitespace character after JSON");
            return Err(message.replacen("after JSON in JSON", "after JSON", 1));
        }
        Ok(true)
    }

    fn key(&mut self, message: &str) -> Scan {
        if !self.eat('"') {
            return self.fail(message);
        }
        self.string()?;
        if !self.eat(':') {
            return self.fail("Expected ':' after property name");
        }
        Ok(())
    }

    fn literal(&mut self, word: &str) -> Result<bool, String> {
        for c in word.chars() {
            if !self.is(c) {
                return self.unexpected();
            }
            self.at += 1;
        }
        Ok(true)
    }

    fn string(&mut self) -> Scan {
        loop {
            match self.peek() {
                None => return self.fail("Unterminated string"),
                Some(0x22) => {
                    self.at += 1;
                    return Ok(());
                }
                Some(0x5c) => {
                    self.at += 1;
                    self.escape()?;
                }
                Some(c) if c < 0x20 => {
                    return self.fail("Bad control character in string literal");
                }
                Some(_) => self.at += 1,
            }
        }
    }

    fn escape(&mut self) -> Scan {
        let Some(c) = self.peek().filter(|c| *c <= 0xff) else {
            return self.unexpected();
        };
        match char::from_u32(u32::from(c)) {
            Some('"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') => self.at += 1,
            Some('u') => {
                for _ in 0..4 {
                    self.at += 1;
                    let hex =
                        self.peek().and_then(|c| char::from_u32(u32::from(c))).is_some_and(|c| c.is_ascii_hexdigit());
                    if !hex {
                        return self.fail("Bad Unicode escape");
                    }
                }
                self.at += 1;
            }
            _ => return self.fail("Bad escaped character"),
        }
        Ok(())
    }

    fn digits(&mut self) {
        while self.is_digit() {
            self.at += 1;
        }
    }

    fn number(&mut self) -> Scan {
        if self.is('-') {
            self.at += 1;
            if !self.is_digit() {
                return self.fail("No number after minus sign");
            }
        }
        if self.is('0') {
            self.at += 1;
            if self.is_digit() {
                return self.fail("Unexpected number");
            }
        } else {
            self.digits();
        }
        if self.is('.') {
            self.at += 1;
            if !self.is_digit() {
                return self.fail("Unterminated fractional number");
            }
            self.digits();
        }
        if self.is('e') || self.is('E') {
            self.at += 1;
            if self.is('+') || self.is('-') {
                self.at += 1;
            }
            if !self.is_digit() {
                return self.fail("Exponent part is missing a number");
            }
            self.digits();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::describe;

    #[test]
    fn matches_messages_recorded_from_the_original_runtime() {
        let cases = include_str!("../tests/json_errors.jsonl");
        let mut mismatches = Vec::new();
        for line in cases.lines() {
            if let Ok((input, expected)) = serde_json::from_str::<(String, Option<String>)>(line) {
                let actual = describe(&input);
                if actual != expected {
                    mismatches.push(format!("{input:?}\n  original {expected:?}\n  port     {actual:?}"));
                }
            }
        }
        assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
    }
}
