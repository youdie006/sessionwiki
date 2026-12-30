//! Terms of two characters, looked up in an index of three.
//!
//! The trigram index has an entry for every three characters in a row, and a `MATCH` for fewer
//! finds nothing. But its entries are sorted, and `fts5vocab` lists them: a term of two
//! characters is what the entries of one range begin with, or, at the very end of a message,
//! what an entry ends with after any other character.

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

/// Every message that contains all `terms`, oldest first, and possibly some that do not: the
/// caller has to look at the text. Missing are only messages of fewer than three characters,
/// which have no entry at all; see [`may_be_all_of_a_message`].
///
/// `None` if the index cannot tell: no term has two characters, their case folds in another
/// way than ASCII, or each of them is in more than `most` messages. That is not worth it, as
/// the newest messages have enough of them.
pub(crate) fn messages_with<'a>(
    conn: &Connection,
    terms: impl Iterator<Item = &'a str>,
    most: usize,
) -> Result<Option<Vec<i64>>> {
    let pairs = pairs(terms);
    if pairs.is_empty() {
        return Ok(None);
    }
    conn.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS temp.sessionwiki_entries
         USING fts5vocab('main', 'msgs', 'instance')",
    )?;
    let mut found = Vec::new();
    for pair in pairs {
        if let Some(messages) = beginning_with(conn, &pair, most)? {
            found.push((pair, messages));
        }
    }
    let mut both: Option<Vec<i64>> = None;
    for (pair, mut messages) in found {
        if !add_ending_with(conn, &pair, &mut messages, most)? {
            continue;
        }
        if let Some(others) = &both {
            messages.retain(|id| others.binary_search(id).is_ok());
        }
        both = Some(messages);
    }
    Ok(both)
}

/// Whether a message of two characters can contain all `terms`.
pub(crate) fn may_be_all_of_a_message<'a>(terms: impl Iterator<Item = &'a str>) -> bool {
    pairs(terms).len() < 2
}

fn pairs<'a>(terms: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut pairs: Vec<String> = terms.filter_map(pair).collect();
    pairs.sort_unstable();
    pairs.dedup();
    pairs
}

/// A term of two characters as the index spells it. `LIKE` folds the case of ASCII letters
/// only and the index that of others too, so a term with such a letter is left out.
fn pair(term: &str) -> Option<String> {
    let caseless = |c: char| c.to_lowercase().eq([c]) && c.to_uppercase().eq([c]);
    let known = |c: char| c.is_ascii() || caseless(c);
    (term.chars().count() == 2 && term.chars().all(known)).then(|| term.to_ascii_lowercase())
}

fn beginning_with(conn: &Connection, pair: &str, most: usize) -> Result<Option<Vec<i64>>> {
    let mut entries = conn.prepare_cached(
        "SELECT doc FROM temp.sessionwiki_entries WHERE term >= ?1 AND term <= ?2",
    )?;
    let mut rows = entries.query(params![pair, format!("{pair}\u{10FFFF}")])?;
    let mut messages = Vec::new();
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        // An entry lists a message once for each time it is there.
        if messages.last() != Some(&id) {
            if messages.len() == most {
                return Ok(None);
            }
            messages.push(id);
        }
    }
    Ok(Some(messages))
}

/// Add the messages with an entry that ends with `pair`. It can begin with any character, of
/// which an index has some thousands: from one that is there it is a step to the next. They
/// are sorted then, unless there are more than `most`: whether it is worth it.
fn add_ending_with(
    conn: &Connection,
    pair: &str,
    messages: &mut Vec<i64>,
    most: usize,
) -> Result<bool> {
    let mut next =
        conn.prepare_cached("SELECT term FROM temp.sessionwiki_entries WHERE term >= ?1 LIMIT 1")?;
    let mut entry =
        conn.prepare_cached("SELECT doc FROM temp.sessionwiki_entries WHERE term = ?1")?;
    let mut from = Some('\0');
    while let Some(c) = from {
        let wanted = format!("{c}{pair}");
        let found: Option<String> = next.query_row([&wanted], |r| r.get(0)).optional()?;
        let Some(found) = found else { break };
        if found == wanted {
            let mut rows = entry.query([&wanted])?;
            while let Some(row) = rows.next()? {
                let id = row.get(0)?;
                if messages.last() != Some(&id) {
                    messages.push(id);
                }
                // The same message can be there under several entries.
                if messages.len() > 2 * most {
                    sort(messages);
                    if messages.len() > most {
                        return Ok(false);
                    }
                }
            }
        }
        let first = found.chars().next().unwrap_or(c);
        from = if first > c {
            Some(first)
        } else {
            (c..=char::MAX).nth(1)
        };
    }
    sort(messages);
    Ok(messages.len() <= most)
}

fn sort(messages: &mut Vec<i64>) {
    messages.sort_unstable();
    messages.dedup();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index_of(texts: &[&str]) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE VIRTUAL TABLE msgs USING fts5(text, tokenize='trigram')")
            .unwrap();
        for text in texts {
            conn.execute("INSERT INTO msgs(text) VALUES (?1)", [text])
                .unwrap();
        }
        conn
    }

    fn found(conn: &Connection, terms: &[&str], most: usize) -> Option<Vec<i64>> {
        messages_with(conn, terms.iter().copied(), most).unwrap()
    }

    #[test]
    fn a_pair_is_found_wherever_it_is() {
        let conn = index_of(&[
            "계정이 둘",
            "내 계정",
            "계좌",
            "a계정",
            "계정",
            "\u{10FFFF}계정",
        ]);
        assert_eq!(found(&conn, &["계정"], 9), Some(vec![1, 2, 4, 6]));
        assert_eq!(found(&conn, &["계정", "둘", " 둘"], 9), Some(vec![1]));
        assert_eq!(found(&conn, &["없다"], 9), Some(vec![]));
        let conn = index_of(&["the DB", "db\u{10FFFF}", "d b"]);
        assert_eq!(found(&conn, &["Db"], 9), Some(vec![1, 2]));
    }

    #[test]
    fn a_term_that_the_index_cannot_look_up_is_left_to_the_others() {
        let conn = index_of(&["계정 전환", "계정 삭제", "계정", "é1é"]);
        for terms in [&["계"][..], &["계정이"], &["É1"], &[]] {
            assert_eq!(found(&conn, terms, 9), None, "{terms:?}");
        }
        assert_eq!(found(&conn, &["계", "삭제"], 9), Some(vec![2]));
        assert_eq!(found(&conn, &["é1", "삭제"], 9), Some(vec![2]));
        // One that is everywhere as well.
        assert_eq!(found(&conn, &["계정"], 1), None);
        assert_eq!(found(&conn, &["계정", "전환"], 1), Some(vec![1]));
    }

    #[test]
    fn a_term_that_most_messages_end_with_is_common_too() {
        let conn = index_of(&["내 계정", "네 계정", "내계정", "내계정 네계정", "전환"]);
        assert_eq!(found(&conn, &["계정"], 3), None);
        // However often one message has it.
        assert_eq!(found(&conn, &["계정"], 4), Some(vec![1, 2, 3, 4]));
    }
}
