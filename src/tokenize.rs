//! `rsou` FTS5 自定义 tokenizer(中文逐字索引,ASCII 字母数字连续成词)。
//!
//! 规则:
//! - 非 ASCII 的字母数字字符(包括汉字)逐码点成词元;
//! - ASCII 字母数字连续段小写后成一个词元("A4" → "a4");
//! - 空白不产生词元,允许短语匹配排版插入的空格、换行;
//! - 标点及其余非空白字符逐码点成词元,避免短语跳过它们误命中。
//!
//! 上报给 FTS5 的每个词元都带着它在原文中的字节区间,因此 `highlight()`
//! 的标记天然落在原文上,不需要任何坐标映射。
//!
//! 本模块只包含纯逻辑;tokenize 注册统一由 `store::open`/`open_in_memory`
//! 调用 `register` 完成(FTS5 tokenizer 注册是 per-connection 的)。

use rusqlite::Connection;
use rusqlite_ext::{TokenizeReason, Tokenizer, register_tokenizer};
use std::ffi::CStr;
use std::ops::Range;

/// 一个词元及其在原始 UTF-8 文本中的字节区间。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenSpan {
    pub text: String,
    pub range: Range<usize>,
}

/// 分词核心:按模块头规则逐词元回调,不为每个词元建 String。
///
/// 不含 ASCII 大写字母的片段与非 ASCII 码点直接传原文字节切片(零拷贝);含 ASCII 大写字母的片段经一个
/// 复用缓冲小写化后传出。词元区间始终指向原始字符串。
fn for_each_token<E>(
    text: &str,
    index_symbols: bool,
    mut f: impl FnMut(&[u8], Range<usize>) -> Result<(), E>,
) -> Result<(), E> {
    let bytes = text.as_bytes();
    let mut lowered: Vec<u8> = Vec::new();
    let mut iter = text.char_indices().peekable();

    while let Some((start, ch)) = iter.next() {
        if ch.is_ascii_alphanumeric() {
            let mut end = start + ch.len_utf8();
            while let Some(&(next_start, next)) = iter.peek() {
                if next.is_ascii_alphanumeric() {
                    iter.next();
                    end = next_start + next.len_utf8();
                } else {
                    break;
                }
            }
            let token = &bytes[start..end];
            if token.iter().any(u8::is_ascii_uppercase) {
                lowered.clear();
                lowered.extend(token.iter().map(u8::to_ascii_lowercase));
                f(&lowered, start..end)?;
            } else {
                f(token, start..end)?;
            }
        } else if ch.is_alphanumeric() || (index_symbols && !ch.is_whitespace()) {
            let end = start + ch.len_utf8();
            f(&bytes[start..end], start..end)?;
        }
    }

    Ok(())
}

/// 普通查询词、宽松切词及词典条目仍要求含文字或数字,不把纯符号当作词。
pub(crate) fn has_word_tokens(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

/// 不走 SQLite,直接返回当前 `rsou 2` 的词元序列(便于单测与调试)。
///
/// 词元区间始终指向原始字符串,而不是归一化后的副本。
pub fn token_spans(text: &str) -> Vec<TokenSpan> {
    let mut spans = Vec::new();
    for_each_token(text, true, |token, range| {
        spans.push(TokenSpan {
            // 词元一定来自有效 UTF-8(原文字节切片或 ASCII 小写缓冲)。
            text: String::from_utf8(token.to_vec()).expect("词元应为有效 UTF-8"),
            range,
        });
        Ok::<(), std::convert::Infallible>(())
    })
    .expect("for_each_token 不产生错误");
    spans
}

/// 注册名 `rsou` 的 tokenizer,保留旧模式以便打开待迁移的表。
pub struct RsouTokenizer {
    index_symbols: bool,
}

impl Tokenizer for RsouTokenizer {
    type Global = ();

    fn name() -> &'static CStr {
        c"rsou"
    }

    fn new(_global: &Self::Global, args: Vec<String>) -> Result<Self, rusqlite::Error> {
        let index_symbols = match args.as_slice() {
            [] => false,
            [mode] if matches!(mode.as_str(), "0" | "1") => false,
            [mode] if mode == "2" => true,
            _ => {
                return Err(rusqlite::Error::InvalidParameterName(
                    "rsou tokenizer 只接受模式 0、1 或 2".to_owned(),
                ));
            }
        };
        Ok(Self { index_symbols })
    }

    fn tokenize<TKF>(
        &mut self,
        _reason: TokenizeReason,
        text: &[u8],
        mut push_token: TKF,
    ) -> Result<(), rusqlite::Error>
    where
        TKF: FnMut(&[u8], Range<usize>, bool) -> Result<(), rusqlite::Error>,
    {
        let text = std::str::from_utf8(text)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        for_each_token(text, self.index_symbols, |token, range| {
            push_token(token, range, false)
        })
    }
}

/// 在已打开的连接上注册 `rsou` tokenizer。
///
/// FTS5 tokenizer 注册是 per-connection 的:应用内只允许
/// `store::open`/`store::open_in_memory` 调用本函数,把注册收在一处才能保证
/// 「任何连接都已注册」这条不变式(导出给外部调用方做一次性注册时用)。
pub fn register(connection: &Connection) -> rusqlite::Result<()> {
    register_tokenizer::<RsouTokenizer>(connection, ())
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;

    #[test]
    fn token_spans_preserve_source_ranges() {
        let text = "A4 foo中文，文、档 😀 GB2024 Win7 123 abc A-4 A_4 Ａ４";
        let tokens = token_spans(text);
        let values: Vec<_> = tokens.iter().map(|token| token.text.as_str()).collect();
        assert_eq!(
            values,
            [
                "a4", "foo", "中", "文", "，", "文", "、", "档", "😀", "gb2024", "win7", "123",
                "abc", "a", "-", "4", "a", "_", "4", "Ａ", "４"
            ]
        );
        for token in tokens {
            assert_eq!(text[token.range.clone()].to_ascii_lowercase(), token.text);
            assert!(token.range.end <= text.len());
        }
    }

    #[test]
    fn streaming_tokenize_matches_token_spans() {
        let text = "A4 foo中文,文、档 😀 Bar99";
        let mut streamed: Vec<(String, Range<usize>)> = Vec::new();
        RsouTokenizer::new(&(), vec!["2".into()])
            .unwrap()
            .tokenize(
                TokenizeReason::Document,
                text.as_bytes(),
                |token, range, colocated| {
                    assert!(!colocated);
                    streamed.push((String::from_utf8(token.to_vec()).unwrap(), range));
                    Ok(())
                },
            )
            .unwrap();
        let expected: Vec<(String, Range<usize>)> = token_spans(text)
            .into_iter()
            .map(|span| (span.text, span.range))
            .collect();
        assert_eq!(streamed, expected);
    }

    #[test]
    fn registered_fts5_tokenizer_matches_literal_punctuation() {
        // 分词器与 FTS 表的接线:自定义 tokenizer 能建表、能 MATCH 出正确的行。
        let connection = store::open_in_memory().unwrap();
        connection
            .execute(
                "INSERT INTO documents_fts(rowid, title, content) VALUES (1, '合同', '合同编号 A4'), (2, '噪声', '文、档')",
                [],
            )
            .unwrap();

        let matched: bool = connection
            .query_row(
                "SELECT count(*) > 0 FROM documents_fts \
                 WHERE documents_fts MATCH ?1 AND rowid = 1",
                ["\"合同\""],
                |row| row.get(0),
            )
            .unwrap();
        assert!(matched);
        // contentless-delete 表不存列值:读回恒为 NULL,正文只有 plain_text 一份。
        let title: Option<String> = connection
            .query_row(
                "SELECT title FROM documents_fts WHERE rowid = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(title, None);

        // 标点是短语的一部分,查询里指定的符号也不能被忽略或换成其他符号。
        for (phrase, expected) in [
            ("\"文档\"", 0),
            ("\"文，档\"", 0),
            ("\"文、档\"", 1),
            ("\"、\"", 1),
        ] {
            let count: i64 = connection
                .query_row(
                    "SELECT count(*) FROM documents_fts WHERE documents_fts MATCH ?1",
                    [phrase],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, expected, "{phrase}");
        }
    }
}
