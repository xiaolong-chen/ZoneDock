//! 安全的递归下降尺寸表达式解析器。
//!
//! 支持 `+ - * /`、括号、一元正负号与小数；最终可带 `%`、`px`、`dip`
//! 后缀（大小写不敏感），或使用独立的 `auto`。无后缀数字按百分比处理。

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SizeSpec {
    Percent(f64),
    Px(f64),
    Dip(f64),
    Auto,
}

impl fmt::Display for SizeSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Percent(v) => write!(f, "{v}%"),
            Self::Px(v) => write!(f, "{v}px"),
            Self::Dip(v) => write!(f, "{v}dip"),
            Self::Auto => f.write_str("auto"),
        }
    }
}

/// 解析单个尺寸表达式。非法输入只会返回可读错误，绝不 panic。
pub fn parse_size(input: &str) -> Result<SizeSpec, String> {
    let source = input.trim();
    if source.is_empty() {
        return Err("尺寸表达式为空".to_string());
    }
    if source.eq_ignore_ascii_case("auto") {
        return Ok(SizeSpec::Auto);
    }

    let mut parser = Parser {
        source,
        pos: 0,
        depth: 0,
    };
    let value = parser
        .parse_expr()
        .map_err(|e| format!("无效尺寸表达式 `{source}`：{e}"))?;
    parser.skip_ws();
    let unit = &source[parser.pos..];

    let spec = if unit.is_empty() || unit == "%" {
        SizeSpec::Percent(value)
    } else if unit.eq_ignore_ascii_case("px") {
        SizeSpec::Px(value)
    } else if unit.eq_ignore_ascii_case("dip") {
        SizeSpec::Dip(value)
    } else {
        return Err(format!(
            "无效尺寸表达式 `{source}`：位置 {} 处存在无法识别的单位或多余字符 `{unit}`",
            parser.pos + 1
        ));
    };

    if !spec_value_is_finite(spec) {
        return Err(format!("无效尺寸表达式 `{source}`：数值溢出或不是有限数"));
    }
    Ok(spec)
}

fn spec_value_is_finite(spec: SizeSpec) -> bool {
    match spec {
        SizeSpec::Percent(v) | SizeSpec::Px(v) | SizeSpec::Dip(v) => v.is_finite(),
        SizeSpec::Auto => true,
    }
}

struct Parser<'a> {
    source: &'a str,
    pos: usize,
    depth: usize,
}

const MAX_EXPR_DEPTH: usize = 128;

impl Parser<'_> {
    fn skip_ws(&mut self) {
        while let Some(byte) = self.source.as_bytes().get(self.pos) {
            if byte.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.source.as_bytes().get(self.pos).copied()
    }

    fn parse_expr(&mut self) -> Result<f64, String> {
        let mut value = self.parse_term()?;
        loop {
            self.skip_ws();
            let op = match self.peek() {
                Some(b'+') => b'+',
                Some(b'-') => b'-',
                _ => return Ok(value),
            };
            let op_pos = self.pos;
            self.pos += 1;
            let rhs = self.parse_term()?;
            value = match op {
                b'+' => value + rhs,
                _ => value - rhs,
            };
            self.ensure_finite(value, op_pos)?;
        }
    }

    fn parse_term(&mut self) -> Result<f64, String> {
        let mut value = self.parse_unary()?;
        loop {
            self.skip_ws();
            let op = match self.peek() {
                Some(b'*') => b'*',
                Some(b'/') => b'/',
                _ => return Ok(value),
            };
            let op_pos = self.pos;
            self.pos += 1;
            let rhs = self.parse_unary()?;
            if op == b'/' && rhs == 0.0 {
                return Err(format!("位置 {}：除数不能为零", op_pos + 1));
            }
            value = if op == b'*' { value * rhs } else { value / rhs };
            self.ensure_finite(value, op_pos)?;
        }
    }

    fn parse_unary(&mut self) -> Result<f64, String> {
        self.depth += 1;
        if self.depth > MAX_EXPR_DEPTH {
            self.depth -= 1;
            return Err("表达式嵌套过深（最多 128 层）".to_string());
        }
        let result = self.parse_unary_inner();
        self.depth -= 1;
        result
    }

    fn parse_unary_inner(&mut self) -> Result<f64, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'+') => {
                self.pos += 1;
                self.parse_unary()
            }
            Some(b'-') => {
                let op_pos = self.pos;
                self.pos += 1;
                let value = -self.parse_unary()?;
                self.ensure_finite(value, op_pos)?;
                Ok(value)
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Result<f64, String> {
        self.depth += 1;
        if self.depth > MAX_EXPR_DEPTH {
            self.depth -= 1;
            return Err("表达式嵌套过深（最多 128 层）".to_string());
        }
        let result = self.parse_primary_inner();
        self.depth -= 1;
        result
    }

    fn parse_primary_inner(&mut self) -> Result<f64, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'(') => {
                let open_pos = self.pos;
                self.pos += 1;
                let value = self.parse_expr()?;
                self.skip_ws();
                if self.peek() != Some(b')') {
                    return Err(format!("位置 {}：缺少右括号 `)`", open_pos + 1));
                }
                self.pos += 1;
                Ok(value)
            }
            Some(byte) if byte.is_ascii_digit() || byte == b'.' => self.parse_number(),
            Some(_) => {
                let character = self.source[self.pos..].chars().next().unwrap_or('?');
                Err(format!(
                    "位置 {}：意外的字符 `{character}`",
                    self.pos + 1
                ))
            }
            None => Err("表达式不完整，缺少数字".to_string()),
        }
    }

    fn parse_number(&mut self) -> Result<f64, String> {
        self.skip_ws();
        let start = self.pos;
        let mut saw_digit = false;
        while matches!(self.peek(), Some(byte) if byte.is_ascii_digit()) {
            saw_digit = true;
            self.pos += 1;
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            while matches!(self.peek(), Some(byte) if byte.is_ascii_digit()) {
                saw_digit = true;
                self.pos += 1;
            }
        }
        if !saw_digit {
            return Err(format!("位置 {}：需要十进制数字", start + 1));
        }
        let literal = &self.source[start..self.pos];
        let value = literal
            .parse::<f64>()
            .map_err(|_| format!("位置 {}：无法解析数字 `{literal}`", start + 1))?;
        self.ensure_finite(value, start)?;
        Ok(value)
    }

    fn ensure_finite(&self, value: f64, pos: usize) -> Result<(), String> {
        if value.is_finite() {
            Ok(())
        } else {
            Err(format!("位置 {}：数值溢出，结果不是有限数", pos + 1))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_size, SizeSpec};

    fn close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn bare_numbers_and_percent_suffix_are_percentages() {
        assert_eq!(parse_size("50").unwrap(), SizeSpec::Percent(50.0));
        assert_eq!(parse_size("50%").unwrap(), SizeSpec::Percent(50.0));
        match parse_size("12.5 %").unwrap() {
            SizeSpec::Percent(v) => close(v, 12.5),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parses_arithmetic_precedence_parentheses_and_decimals() {
        match parse_size("100/2").unwrap() {
            SizeSpec::Percent(v) => close(v, 50.0),
            other => panic!("unexpected {other:?}"),
        }
        match parse_size("(100 - 20) / 3").unwrap() {
            SizeSpec::Percent(v) => close(v, 80.0 / 3.0),
            other => panic!("unexpected {other:?}"),
        }
        match parse_size("1 + 2 * 3 - 4 / 2").unwrap() {
            SizeSpec::Percent(v) => close(v, 5.0),
            other => panic!("unexpected {other:?}"),
        }
        match parse_size("+50/3").unwrap() {
            SizeSpec::Percent(v) => close(v, 50.0 / 3.0),
            other => panic!("unexpected {other:?}"),
        }
        match parse_size("-(-2.5) * 2").unwrap() {
            SizeSpec::Percent(v) => close(v, 5.0),
            other => panic!("unexpected {other:?}"),
        }
        match parse_size(".5 + 0.25").unwrap() {
            SizeSpec::Percent(v) => close(v, 0.75),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parses_units_case_insensitively() {
        assert_eq!(parse_size("469px").unwrap(), SizeSpec::Px(469.0));
        assert_eq!(parse_size("469 PX").unwrap(), SizeSpec::Px(469.0));
        assert_eq!(parse_size("313dip").unwrap(), SizeSpec::Dip(313.0));
        assert_eq!(parse_size("313 DiP").unwrap(), SizeSpec::Dip(313.0));
        assert_eq!(parse_size("  AuTo ").unwrap(), SizeSpec::Auto);
        match parse_size("(100-20)/3 px").unwrap() {
            SizeSpec::Px(v) => close(v, 80.0 / 3.0),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn reports_errors_without_panicking() {
        let bad = [
            "", "   ", "abc", "auto+1", "1/0", "1/(2-2)", "(", "1+", "1*", "1..2", "1e3",
            "1%%", "10px extra", "NaN", "inf", "()", "10 px%", "中文",
        ];
        for input in bad {
            assert!(parse_size(input).is_err(), "{input:?} should be rejected");
        }
        let error = parse_size("(100-20").unwrap_err();
        assert!(error.contains("右括号"), "{error}");
        let error = parse_size("1 / 0").unwrap_err();
        assert!(error.contains("除数"), "{error}");
    }

    #[test]
    fn rejects_excessive_nesting_without_stack_overflow() {
        let parens = format!("{}1{}", "(".repeat(10_000), ")".repeat(10_000));
        assert!(parse_size(&parens)
            .unwrap_err()
            .contains("表达式嵌套过深（最多 128 层）"));
        let signs = format!("{}1", "-".repeat(500));
        assert!(parse_size(&signs)
            .unwrap_err()
            .contains("表达式嵌套过深（最多 128 层）"));
    }
}
