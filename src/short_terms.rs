//! Terms of one or two characters, looked up in an index of three.
//!
//! The trigram index has an entry for every three characters in a row, and a `MATCH` for fewer
//! finds nothing. But its entries are sorted, and `fts5vocab` lists them: a short term is what
//! the entries of one range begin with. That leaves the last two characters of a message, which
//! begin no entry. A small index of its own has those.
//!
//! What an earlier version made does not have it. A term of two characters is found without: at
//! the end of a message it is what an entry ends with after any other character.

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

/// How messages end. `lower` folds the case of ASCII letters only, and so does `LIKE`.
const CREATE_ENDS: &str = "CREATE INDEX IF NOT EXISTS idx_messages_end
     ON messages(lower(substr(text, -2)))";

const MESSAGES_ENDING: &str = "SELECT id FROM messages INDEXED BY idx_messages_end
     WHERE lower(substr(text, -2)) >= ?1 AND lower(substr(text, -2)) <= ?2";

const NEXT_END: &str = "SELECT lower(substr(text, -2)) FROM messages INDEXED BY idx_messages_end
     WHERE lower(substr(text, -2)) >= ?1 ORDER BY lower(substr(text, -2)) LIMIT 1";

pub(crate) enum LookUp {
    /// The messages that contain all terms, oldest first, and possibly some that do not: the
    /// caller has to look at the text.
    Found {
        messages: Vec<i64>,
        /// Whether those of one or two characters are among them. They have no entry in the
        /// trigram index.
        with_tiny: bool,
    },
    /// The index of how messages end would do it: see [`index_ends`].
    NeedsEnds,
    /// Each of them is in more than `most` messages. That is not worth it, as the newest
    /// messages have enough of them.
    Common,
    /// No term is short, or their case folds in another way than ASCII.
    Nothing,
}

pub(crate) fn look_up<'a>(
    conn: &Connection,
    terms: impl Iterator<Item = &'a str>,
    most: usize,
) -> Result<LookUp> {
    let mut terms: Vec<String> = terms.filter_map(short_term).collect();
    // One character is in many more messages than two: the text is looked at for it.
    let longest = terms.iter().map(|term| term.chars().count()).max();
    terms.retain(|term| Some(term.chars().count()) == longest);
    terms.sort_unstable();
    terms.dedup();
    if terms.is_empty() {
        return Ok(LookUp::Nothing);
    }
    conn.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS temp.sessionwiki_entries
         USING fts5vocab('main', 'msgs', 'instance')",
    )?;
    let mut found = Vec::new();
    for term in &terms {
        let mut messages = Messages::new(most);
        if add_beginning_with(conn, term, &mut messages)? {
            found.push((term, messages));
        }
    }
    if found.is_empty() {
        return Ok(LookUp::Common);
    }
    let ends = has_ends(conn)?;
    if !ends && longest == Some(1) {
        return Ok(LookUp::NeedsEnds);
    }
    let mut all: Option<Vec<i64>> = None;
    for (term, mut messages) in found {
        let few = if ends {
            add_ending_with(conn, term, &mut messages)?
        } else {
            add_in_entries_ending_with(conn, term, &mut messages)?
        };
        let Some(mut messages) = few.then(|| messages.sorted()).flatten() else {
            continue;
        };
        if let Some(others) = &all {
            messages.retain(|id| others.binary_search(id).is_ok());
        }
        all = Some(messages);
    }
    Ok(match all {
        Some(messages) => LookUp::Found {
            messages,
            // A message of two characters cannot have two terms of two.
            with_tiny: ends || terms.len() > 1,
        },
        None => LookUp::Common,
    })
}

/// A term of one or two characters as the index spells it. `LIKE` folds the case of ASCII
/// letters only and the trigram index that of others too, so a term with one is left out.
fn short_term(term: &str) -> Option<String> {
    let caseless = |c: char| c.to_lowercase().eq([c]) && c.to_uppercase().eq([c]);
    let known = |c: char| c.is_ascii() || caseless(c);
    (term.chars().count() < 3 && term.chars().all(known)).then(|| term.to_ascii_lowercase())
}

/// The ids of messages, until there are more than `most`.
struct Messages {
    ids: Vec<i64>,
    most: usize,
}

impl Messages {
    fn new(most: usize) -> Self {
        let ids = Vec::new();
        Messages { ids, most }
    }

    /// Whether there are not too many yet. A message can come several times.
    fn add(&mut self, id: i64) -> bool {
        if self.ids.last() != Some(&id) {
            self.ids.push(id);
        }
        if self.ids.len() > 2 * self.most {
            self.sort();
        }
        self.ids.len() <= 2 * self.most
    }

    fn sort(&mut self) {
        self.ids.sort_unstable();
        self.ids.dedup();
    }

    fn sorted(mut self) -> Option<Vec<i64>> {
        self.sort();
        (self.ids.len() <= self.most).then_some(self.ids)
    }
}

/// What a string that begins with `term` is not greater than.
fn last_with(term: &str) -> String {
    format!("{term}{}", char::MAX)
}

fn add_beginning_with(conn: &Connection, term: &str, messages: &mut Messages) -> Result<bool> {
    let mut entries = conn.prepare_cached(
        "SELECT doc FROM temp.sessionwiki_entries WHERE term >= ?1 AND term <= ?2",
    )?;
    let mut rows = entries.query(params![term, last_with(&last_with(term))])?;
    while let Some(row) = rows.next()? {
        if !messages.add(row.get(0)?) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Add the messages with an entry that ends with a term of two characters.
fn add_in_entries_ending_with(
    conn: &Connection,
    term: &str,
    messages: &mut Messages,
) -> Result<bool> {
    let mut next =
        conn.prepare_cached("SELECT term FROM temp.sessionwiki_entries WHERE term >= ?1 LIMIT 1")?;
    let mut entry =
        conn.prepare_cached("SELECT doc FROM temp.sessionwiki_entries WHERE term = ?1")?;
    after_any_character(
        term,
        |from| Ok(next.query_row([from], |r| r.get(0)).optional()?),
        |wanted| {
            let mut rows = entry.query([wanted])?;
            while let Some(row) = rows.next()? {
                if !messages.add(row.get(0)?) {
                    return Ok(false);
                }
            }
            Ok(true)
        },
    )
}

/// Add the messages that have the term as the last or the next to last of their characters, or
/// as all of them.
fn add_ending_with(conn: &Connection, term: &str, messages: &mut Messages) -> Result<bool> {
    let mut range = conn.prepare_cached(MESSAGES_ENDING)?;
    let mut add = |from: &str, to: &str| -> Result<bool> {
        let mut rows = range.query([from, to])?;
        while let Some(row) = rows.next()? {
            if !messages.add(row.get(0)?) {
                return Ok(false);
            }
        }
        Ok(true)
    };
    if term.chars().count() == 2 {
        return add(term, term);
    }
    if !add(term, &last_with(term))? {
        return Ok(false);
    }
    let mut next = conn.prepare_cached(NEXT_END)?;
    after_any_character(
        term,
        |from| Ok(next.query_row([from], |r| r.get(0)).optional()?),
        |wanted| add(wanted, wanted),
    )
}

/// Call `found` for each string of a sorted list that is one character and then `term`, until
/// it returns false. `next` gives the first of the list that is not less than a string.
///
/// There are some thousands of characters that one can begin with: from one that is there it is
/// a step to the next.
fn after_any_character(
    term: &str,
    mut next: impl FnMut(&str) -> Result<Option<String>>,
    mut found: impl FnMut(&str) -> Result<bool>,
) -> Result<bool> {
    let mut from = Some('\0');
    while let Some(c) = from {
        let wanted = format!("{c}{term}");
        let Some(at) = next(&wanted)? else { break };
        if at == wanted && !found(&wanted)? {
            return Ok(false);
        }
        let first = at.chars().next().unwrap_or(c);
        from = if first > c {
            Some(first)
        } else {
            (c..=char::MAX).nth(1)
        };
    }
    Ok(true)
}

fn has_ends(conn: &Connection) -> Result<bool> {
    let mut index = conn.prepare_cached(
        "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_messages_end'",
    )?;
    Ok(index.exists([])?)
}

/// Make the index of how messages end where there is no message yet.
pub(crate) fn index_ends_of_none(conn: &Connection) -> Result<()> {
    if !conn.prepare("SELECT 1 FROM messages")?.exists([])? {
        conn.execute_batch(CREATE_ENDS)?;
    }
    Ok(())
}

/// Make the index of how messages end, which reads every message once. Whether it is there: it
/// is not if somebody else writes at that moment, or if this connection may only read.
pub(crate) fn index_ends(conn: &Connection) -> Result<bool> {
    if has_ends(conn)? {
        return Ok(true);
    }
    if conn.is_readonly(rusqlite::MAIN_DB)? {
        return Ok(false);
    }
    // Read without the lock, which is most of the time: 84 s of 93 on an index of 21 GB.
    conn.query_row(
        "SELECT count(lower(substr(text, -2))) FROM messages",
        [],
        |_| Ok(()),
    )?;
    conn.busy_timeout(std::time::Duration::ZERO)?;
    let made = conn.execute_batch(CREATE_ENDS);
    conn.busy_timeout(std::time::Duration::from_millis(5000))?;
    match made {
        Ok(()) => Ok(true),
        Err(rusqlite::Error::SqliteFailure(..)) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index_of(texts: &[&str], ends: bool) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE VIRTUAL TABLE msgs USING fts5(text, tokenize='trigram');
             CREATE TABLE messages(id INTEGER PRIMARY KEY, text TEXT NOT NULL);",
        )
        .unwrap();
        for text in texts {
            for table in ["msgs", "messages"] {
                conn.execute(&format!("INSERT INTO {table}(text) VALUES (?1)"), [text])
                    .unwrap();
            }
        }
        assert!(!ends || index_ends(&conn).unwrap());
        conn
    }

    /// The messages, and whether tiny ones are among them.
    fn found(conn: &Connection, terms: &[&str], most: usize) -> Option<(Vec<i64>, bool)> {
        match look_up(conn, terms.iter().copied(), most).unwrap() {
            LookUp::Found {
                messages,
                with_tiny,
            } => Some((messages, with_tiny)),
            LookUp::NeedsEnds => panic!("{terms:?} needs the ends"),
            LookUp::Common | LookUp::Nothing => None,
        }
    }

    #[test]
    fn a_pair_is_found_wherever_it_is() {
        let texts = [
            "계정이 둘",
            "내 계정",
            "계좌",
            "a계정",
            "계정",
            "\u{10FFFF}계정",
        ];
        let conn = index_of(&texts, false);
        assert_eq!(found(&conn, &["계정"], 9), Some((vec![1, 2, 4, 6], false)));
        assert_eq!(found(&conn, &["계정", "이 "], 9), Some((vec![1], true)));
        assert_eq!(found(&conn, &["없다"], 9), Some((vec![], false)));
        let conn = index_of(&texts, true);
        assert_eq!(
            found(&conn, &["계정"], 9),
            Some((vec![1, 2, 4, 5, 6], true))
        );
        for ends in [false, true] {
            let conn = index_of(&["the DB", "db\u{10FFFF}", "d b"], ends);
            assert_eq!(found(&conn, &["Db"], 9), Some((vec![1, 2], ends)));
        }
    }

    #[test]
    fn a_single_character_needs_the_ends() {
        let texts = [
            "뷁은",
            "은뷁",
            "뷁은 말",
            "말 뷁은",
            "말은 뷁",
            "뷁",
            "말",
            "\u{10FFFF}뷁",
        ];
        let conn = index_of(&texts, false);
        assert!(matches!(
            look_up(&conn, ["뷁"].into_iter(), 9).unwrap(),
            LookUp::NeedsEnds
        ));
        // One that is everywhere does not.
        assert_eq!(found(&index_of(&["말이다"; 4], false), &["말"], 1), None);
        assert!(index_ends(&conn).unwrap());
        let all = vec![1, 2, 3, 4, 5, 6, 8];
        assert_eq!(found(&conn, &["뷁"], 9), Some((all, true)));
        assert_eq!(found(&conn, &["뷁", "말"], 9), Some((vec![3, 4, 5], true)));
        // The text is looked at for it if there is a longer one.
        assert_eq!(found(&conn, &["뷁", "말은"], 9), Some((vec![5], true)));
    }

    /// With another expression in it the results would be right, and take as long as before.
    #[test]
    fn the_index_of_the_ends_is_searched_and_not_read_from_end_to_end() {
        let conn = index_of(&["뷁"], true);
        for sql in [MESSAGES_ENDING, NEXT_END] {
            let plan: String = conn
                .query_row(&format!("EXPLAIN QUERY PLAN {sql}"), ["a", "b"], |r| {
                    r.get("detail")
                })
                .or_else(|_| {
                    conn.query_row(&format!("EXPLAIN QUERY PLAN {sql}"), ["a"], |r| {
                        r.get("detail")
                    })
                })
                .unwrap();
            assert!(plan.starts_with("SEARCH messages"), "{plan}");
        }
    }

    #[test]
    fn a_term_that_the_index_cannot_look_up_is_left_to_the_others() {
        for ends in [false, true] {
            let conn = index_of(&["계정 전환", "계정 삭제", "계정", "é1é"], ends);
            for terms in [&["계정이"][..], &["É1"], &["é"], &[]] {
                assert_eq!(found(&conn, terms, 9), None, "{terms:?}");
            }
            assert_eq!(found(&conn, &["é1", "삭제"], 9), Some((vec![2], ends)));
            // One that is everywhere as well.
            assert_eq!(found(&conn, &["계정"], 1), None);
            assert_eq!(found(&conn, &["계정", "전환"], 1), Some((vec![1], true)));
        }
    }

    #[test]
    fn a_term_that_most_messages_end_with_is_common_too() {
        let texts = ["내 계정", "네 계정", "내계정", "내계정 네계정", "전환"];
        for ends in [false, true] {
            let conn = index_of(&texts, ends);
            assert_eq!(found(&conn, &["계정"], 3), None);
            // However often one message has it.
            let four = Some((vec![1, 2, 3, 4], ends));
            assert_eq!(found(&conn, &["계정"], 4), four);
        }
        let conn = index_of(&texts, true);
        assert_eq!(found(&conn, &["정"], 3), None);
        assert_eq!(found(&conn, &["정"], 4), Some((vec![1, 2, 3, 4], true)));
    }
}
