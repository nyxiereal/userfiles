use std::{
    path::Path,
    sync::{
        Arc,
        mpsc::{self, SyncSender},
    },
    thread::{self, JoinHandle},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{NaiveDateTime, Utc};
use redb::{
    Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition,
    WriteTransaction,
};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const QUESTIONS: TableDefinition<&str, &str> = TableDefinition::new("questions");
const UPDATED: TableDefinition<(&str, &str), ()> = TableDefinition::new("updated");
const UNANSWERED: TableDefinition<&str, ()> = TableDefinition::new("unanswered");
const META: TableDefinition<&str, u64> = TableDefinition::new("metadata");
const SCHEMA_VERSION: u64 = 1;

pub struct Store {
    db: Arc<Database>,
    writes: Option<SyncSender<WriteRequest>>,
    writer: Option<JoinHandle<()>>,
}

enum WriteOperation {
    Lookup {
        id: String,
        question_type: String,
    },
    Answer {
        id: String,
        question_type: String,
        answer: Value,
    },
}

enum WriteOutput {
    Question(QuestionResponse),
    Saved(bool),
}

struct WriteRequest {
    operation: WriteOperation,
    reply: SyncSender<Result<WriteOutput>>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Question {
    question_id: String,
    question_type: Option<String>,
    correct_answers: Option<String>,
    created_at: String,
    updated_at: String,
}

#[derive(Deserialize)]
struct StoredAnswer {
    question_type: Option<String>,
    correct_answers: Option<String>,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionResponse {
    has_answer: bool,
    correct_answers: Value,
    question_type: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionView {
    question_id: String,
    question_type: Option<String>,
    correct_answers: Option<Value>,
    created_at: String,
    updated_at: String,
}

impl QuestionResponse {
    fn new(question_type: Option<&str>, answer: Option<&str>, requested: &str) -> Self {
        Self {
            has_answer: answer.is_some(),
            correct_answers: answer.map_or(Value::Null, parse_answer),
            question_type: resolve_type(question_type, answer, requested),
        }
    }
}

pub fn normalize_type(value: &str) -> String {
    value.trim().to_uppercase()
}

pub fn parse_answer(value: &str) -> Value {
    match value {
        "None" => Value::Null,
        "True" => Value::Bool(true),
        "False" => Value::Bool(false),
        _ => serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.to_owned())),
    }
}

pub fn infer_type(value: &Value) -> &'static str {
    match value {
        Value::Number(_) => "MCQ",
        Value::String(_) => "BLANK",
        Value::Array(values) if values.is_empty() => "OPEN",
        Value::Array(values) if values.iter().all(Value::is_number) => "MSQ",
        _ => "",
    }
}

impl Question {
    fn resolved_type(&self, requested: &str) -> String {
        resolve_type(
            self.question_type.as_deref(),
            self.correct_answers.as_deref(),
            requested,
        )
    }

    fn response(&self, requested: &str) -> QuestionResponse {
        QuestionResponse::new(
            self.question_type.as_deref(),
            self.correct_answers.as_deref(),
            requested,
        )
    }
}

fn resolve_type(question_type: Option<&str>, answer: Option<&str>, requested: &str) -> String {
    let stored = normalize_type(question_type.unwrap_or_default());
    if !stored.is_empty() {
        return stored;
    }
    let requested = normalize_type(requested);
    if !requested.is_empty() {
        return requested;
    }
    answer.map_or_else(String::new, |raw| {
        let raw = raw.trim();
        if raw.is_empty() || raw == "None" {
            String::new()
        } else {
            infer_type(&parse_answer(raw)).to_owned()
        }
    })
}

fn now() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
}

fn api_timestamp(raw: &str) -> String {
    let parsed = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S%.f"));
    match parsed {
        Ok(parsed) => {
            let formatted = parsed.format("%Y-%m-%dT%H:%M:%S%.9f").to_string();
            format!("{}Z", formatted.trim_end_matches('0').trim_end_matches('.'))
        }
        Err(_) => raw.to_owned(),
    }
}

impl Store {
    pub fn open(data_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(data_dir).context("create data directory")?;
        let db = Database::builder()
            .set_cache_size(32 * 1024 * 1024)
            .create(data_dir.join("quiz_data.redb"))
            .context("open redb database")?;
        let mut store = Self {
            db: Arc::new(db),
            writes: None,
            writer: None,
        };
        store.initialize(&data_dir.join("quiz_data.db"))?;
        let (sender, receiver) = mpsc::sync_channel::<WriteRequest>(128);
        let writer_db = store.db.clone();
        store.writer = Some(
            thread::Builder::new()
                .name("database-writer".into())
                .spawn(move || {
                    while let Ok(first) = receiver.recv() {
                        let mut batch = Vec::with_capacity(64);
                        batch.push(first);
                        batch.extend(receiver.try_iter().take(63));
                        let result = Self::write_batch(&writer_db, &batch);
                        match result {
                            Ok(outputs) => {
                                for (request, output) in batch.into_iter().zip(outputs) {
                                    let _ = request.reply.send(Ok(output));
                                }
                            }
                            Err(error) => {
                                let error = error.to_string();
                                for request in batch {
                                    let _ = request.reply.send(Err(anyhow::anyhow!(error.clone())));
                                }
                            }
                        }
                    }
                })?,
        );
        store.writes = Some(sender);
        Ok(store)
    }

    fn write_batch(db: &Database, batch: &[WriteRequest]) -> Result<Vec<WriteOutput>> {
        let transaction = db.begin_write()?;
        let outputs = batch
            .iter()
            .map(|request| match &request.operation {
                WriteOperation::Lookup { id, question_type } => {
                    Self::lookup_for_write(&transaction, id, question_type)
                        .map(WriteOutput::Question)
                }
                WriteOperation::Answer {
                    id,
                    question_type,
                    answer,
                } => Self::save_answer_for_write(&transaction, id, question_type, answer)
                    .map(WriteOutput::Saved),
            })
            .collect::<Result<Vec<_>>>()?;
        transaction.commit()?;
        Ok(outputs)
    }

    fn write(&self, operation: WriteOperation) -> Result<WriteOutput> {
        let (reply, result) = mpsc::sync_channel(1);
        self.writes
            .as_ref()
            .context("database writer is closed")?
            .send(WriteRequest { operation, reply })
            .map_err(|_| anyhow::anyhow!("database writer stopped"))?;
        result.recv().context("database writer did not reply")?
    }

    fn initialize(&self, sqlite_path: &Path) -> Result<()> {
        let tx = self.db.begin_write()?;
        {
            let mut meta = tx.open_table(META)?;
            let version = meta.get("schema_version")?.map(|v| v.value());
            if let Some(version) = version {
                ensure!(
                    version == SCHEMA_VERSION,
                    "unsupported database schema {version}"
                );
                return Ok(());
            }
            ensure!(
                tx.open_table(QUESTIONS)?.is_empty()?,
                "database has records without a schema version"
            );
            tx.open_table(UPDATED)?;
            tx.open_table(UNANSWERED)?;
            meta.insert("total", 0)?;
            meta.insert("answered", 0)?;
        }
        let mut total = 0u64;
        let mut answered = 0u64;
        if sqlite_path.exists() {
            let mut sqlite =
                Connection::open_with_flags(sqlite_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .context("open legacy SQLite database")?;
            sqlite.busy_timeout(std::time::Duration::from_secs(30))?;
            let snapshot = sqlite.transaction()?;
            let integrity: String =
                snapshot.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
            ensure!(
                integrity == "ok",
                "legacy SQLite integrity check failed: {integrity}"
            );
            let expected = snapshot.query_row("SELECT COUNT(*) FROM questions", [], |row| {
                row.get::<_, i64>(0)
            })? as u64;
            {
                let mut statement = snapshot.prepare("SELECT question_id, question_type, correct_answers, created_at, updated_at FROM questions")?;
                let mut rows = statement.query([])?;
                let mut questions = tx.open_table(QUESTIONS)?;
                let mut updated = tx.open_table(UPDATED)?;
                let mut unanswered = tx.open_table(UNANSWERED)?;
                while let Some(row) = rows.next()? {
                    let mut question = Question {
                        question_id: row.get(0)?,
                        question_type: row.get(1)?,
                        correct_answers: row.get(2)?,
                        created_at: row.get(3)?,
                        updated_at: row.get(4)?,
                    };
                    if normalize_type(question.question_type.as_deref().unwrap_or_default())
                        .is_empty()
                    {
                        let inferred = question.resolved_type("");
                        if !inferred.is_empty() {
                            question.question_type = Some(inferred);
                        }
                    }
                    let encoded = serde_json::to_string(&question)?;
                    ensure!(
                        questions
                            .insert(question.question_id.as_str(), encoded.as_str())?
                            .is_none(),
                        "duplicate legacy question ID"
                    );
                    updated.insert(
                        (question.updated_at.as_str(), question.question_id.as_str()),
                        (),
                    )?;
                    if question.correct_answers.is_some() {
                        answered += 1;
                    } else {
                        unanswered.insert(question.question_id.as_str(), ())?;
                    }
                    total += 1;
                }
            }
            ensure!(
                total == expected,
                "migration count mismatch: read {total}, expected {expected}"
            );
            tracing::info!(total, answered, "imported legacy SQLite database");
        }
        {
            let mut meta = tx.open_table(META)?;
            meta.insert("total", total)?;
            meta.insert("answered", answered)?;
            meta.insert("schema_version", SCHEMA_VERSION)?;
        }
        tx.commit().context("commit database initialization")?;
        Ok(())
    }

    fn get(&self, id: &str) -> Result<Option<StoredAnswer>> {
        let tx = self.db.begin_read()?;
        let table = tx.open_table(QUESTIONS)?;
        table
            .get(id)?
            .map(|value| serde_json::from_str(value.value()).map_err(Into::into))
            .transpose()
    }

    pub fn lookup(&self, id: &str, requested_type: &str) -> Result<QuestionResponse> {
        if let Some(question) = self.get(id)? {
            let response = QuestionResponse::new(
                question.question_type.as_deref(),
                question.correct_answers.as_deref(),
                requested_type,
            );
            if question
                .question_type
                .as_deref()
                .is_some_and(|kind| !kind.trim().is_empty())
                || response.question_type.is_empty()
            {
                return Ok(response);
            }
        }
        match self.write(WriteOperation::Lookup {
            id: id.to_owned(),
            question_type: requested_type.to_owned(),
        })? {
            WriteOutput::Question(response) => Ok(response),
            WriteOutput::Saved(_) => bail!("unexpected database writer response"),
        }
    }

    fn lookup_for_write(
        tx: &WriteTransaction,
        id: &str,
        requested_type: &str,
    ) -> Result<QuestionResponse> {
        let existing = Self::get_for_write(tx, id)?;
        let timestamp = now();
        let mut question = existing.clone().unwrap_or_else(|| Question {
            question_id: id.to_owned(),
            question_type: None,
            correct_answers: None,
            created_at: timestamp.clone(),
            updated_at: timestamp.clone(),
        });
        if normalize_type(question.question_type.as_deref().unwrap_or_default()).is_empty() {
            let resolved = question.resolved_type(requested_type);
            if !resolved.is_empty() {
                question.question_type = Some(resolved);
                question.updated_at = timestamp;
            }
        }
        if existing.is_none()
            || question.question_type != existing.as_ref().and_then(|q| q.question_type.clone())
        {
            Self::put(tx, existing.as_ref(), &question)?;
        }
        Ok(question.response(requested_type))
    }

    pub fn save_answer(&self, id: &str, question_type: &str, answer: Value) -> Result<bool> {
        if answer.is_null() {
            bail!("cannot store a null answer");
        }
        if self
            .get(id)?
            .is_some_and(|question| question.correct_answers.is_some())
        {
            return Ok(false);
        }
        match self.write(WriteOperation::Answer {
            id: id.to_owned(),
            question_type: question_type.to_owned(),
            answer,
        })? {
            WriteOutput::Saved(saved) => Ok(saved),
            WriteOutput::Question(_) => bail!("unexpected database writer response"),
        }
    }

    fn save_answer_for_write(
        tx: &WriteTransaction,
        id: &str,
        question_type: &str,
        answer: &Value,
    ) -> Result<bool> {
        let existing = Self::get_for_write(tx, id)?;
        if existing
            .as_ref()
            .is_some_and(|q| q.correct_answers.is_some())
        {
            return Ok(false);
        }
        let timestamp = now();
        let mut question = existing.clone().unwrap_or_else(|| Question {
            question_id: id.to_owned(),
            question_type: None,
            correct_answers: None,
            created_at: timestamp.clone(),
            updated_at: timestamp.clone(),
        });
        let question_type = normalize_type(question_type);
        if !question_type.is_empty() {
            question.question_type = Some(question_type);
        }
        question.correct_answers = Some(serde_json::to_string(answer)?);
        question.updated_at = timestamp;
        Self::put(tx, existing.as_ref(), &question)?;
        Ok(true)
    }

    fn get_for_write(tx: &WriteTransaction, id: &str) -> Result<Option<Question>> {
        let table = tx.open_table(QUESTIONS)?;
        table
            .get(id)?
            .map(|value| serde_json::from_str(value.value()).map_err(Into::into))
            .transpose()
    }

    fn put(tx: &WriteTransaction, previous: Option<&Question>, question: &Question) -> Result<()> {
        let encoded = serde_json::to_string(question)?;
        tx.open_table(QUESTIONS)?
            .insert(question.question_id.as_str(), encoded.as_str())?;
        {
            let mut updated = tx.open_table(UPDATED)?;
            if let Some(previous) = previous {
                updated.remove((previous.updated_at.as_str(), previous.question_id.as_str()))?;
            }
            updated.insert(
                (question.updated_at.as_str(), question.question_id.as_str()),
                (),
            )?;
        }
        {
            let mut unanswered = tx.open_table(UNANSWERED)?;
            if question.correct_answers.is_none() {
                unanswered.insert(question.question_id.as_str(), ())?;
            } else {
                unanswered.remove(question.question_id.as_str())?;
            }
        }
        let mut meta = tx.open_table(META)?;
        if previous.is_none() {
            let total = meta.get("total")?.context("missing total count")?.value();
            meta.insert("total", total + 1)?;
        }
        if question.correct_answers.is_some()
            && previous.is_none_or(|q| q.correct_answers.is_none())
        {
            let answered = meta
                .get("answered")?
                .context("missing answered count")?
                .value();
            meta.insert("answered", answered + 1)?;
        }
        Ok(())
    }

    pub fn stats(&self) -> Result<Value> {
        let tx = self.db.begin_read()?;
        let meta = tx.open_table(META)?;
        let total = meta.get("total")?.context("missing total count")?.value();
        let answered = meta
            .get("answered")?
            .context("missing answered count")?
            .value();
        ensure!(answered <= total, "invalid database counts");
        Ok(
            json!({"totalQuestions": total, "answeredQuestions": answered, "unansweredQuestions": total - answered}),
        )
    }

    pub fn questions(&self, offset: usize, limit: Option<usize>) -> Result<Vec<QuestionView>> {
        let tx = self.db.begin_read()?;
        let questions = tx.open_table(QUESTIONS)?;
        let updated = tx.open_table(UPDATED)?;
        let mut result = Vec::new();
        for entry in updated
            .iter()?
            .rev()
            .skip(offset)
            .take(limit.unwrap_or(usize::MAX))
        {
            let (key, _) = entry?;
            let (_, id) = key.value();
            let record = questions
                .get(id)?
                .context("updated index references missing question")?;
            let question: Question = serde_json::from_str(record.value())?;
            let question_type = question.resolved_type("");
            result.push(QuestionView {
                question_id: question.question_id,
                question_type: if question_type.is_empty() {
                    None
                } else {
                    Some(question_type)
                },
                correct_answers: question.correct_answers.as_deref().map(parse_answer),
                created_at: api_timestamp(&question.created_at),
                updated_at: api_timestamp(&question.updated_at),
            });
        }
        Ok(result)
    }

    pub fn cleanup(&self) -> Result<Value> {
        let tx = self.db.begin_write()?;
        let (before, ids) = {
            let meta = tx.open_table(META)?;
            let before = meta.get("total")?.context("missing total count")?.value();
            let unanswered = tx.open_table(UNANSWERED)?;
            let ids = unanswered
                .iter()?
                .map(|entry| entry.map(|(key, _)| key.value().to_owned()))
                .collect::<Result<Vec<_>, _>>()?;
            (before, ids)
        };
        {
            let mut questions = tx.open_table(QUESTIONS)?;
            let mut updated = tx.open_table(UPDATED)?;
            let mut unanswered = tx.open_table(UNANSWERED)?;
            for id in &ids {
                let previous = questions
                    .remove(id.as_str())?
                    .context("unanswered index references missing question")?;
                let previous: Question = serde_json::from_str(previous.value())?;
                ensure!(
                    previous.correct_answers.is_none(),
                    "unanswered index references answered question"
                );
                updated.remove((previous.updated_at.as_str(), id.as_str()))?;
                unanswered.remove(id.as_str())?;
            }
        }
        let deleted = ids.len() as u64;
        tx.open_table(META)?.insert(
            "total",
            before
                .checked_sub(deleted)
                .context("invalid unanswered count")?,
        )?;
        tx.commit()?;
        Ok(json!({"success": true, "deletedCount": deleted, "countBefore": before}))
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.writes.take();
        if let Some(writer) = self.writer.take()
            && writer.join().is_err()
        {
            tracing::error!("database writer panicked");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    fn legacy_db(directory: &Path) -> Connection {
        let connection = Connection::open(directory.join("quiz_data.db")).unwrap();
        connection.execute_batch("CREATE TABLE questions (question_id TEXT PRIMARY KEY, question_type TEXT, correct_answers TEXT, created_at TEXT, updated_at TEXT)").unwrap();
        connection
    }

    #[test]
    fn migration_preserves_legacy_values_and_does_not_restore_deleted_rows() {
        let directory = tempfile::tempdir().unwrap();
        let sqlite = legacy_db(directory.path());
        for (id, answer) in [
            ("number", Some("0")),
            ("text", Some("Paris")),
            ("multiple", Some("[0, 2]")),
            ("empty", Some("[]")),
            ("none", Some("None")),
            ("boolean", Some("True")),
            ("unknown", None),
        ] {
            sqlite.execute("INSERT INTO questions VALUES (?, NULL, ?, '2026-01-01T00:00:00', '2026-01-02T00:00:00')", (id, answer)).unwrap();
        }
        let store = Store::open(directory.path()).unwrap();
        assert_eq!(
            store.stats().unwrap(),
            json!({"totalQuestions": 7, "answeredQuestions": 6, "unansweredQuestions": 1})
        );
        for (id, answer, kind) in [
            ("number", json!(0), "MCQ"),
            ("text", json!("Paris"), "BLANK"),
            ("multiple", json!([0, 2]), "MSQ"),
            ("empty", json!([]), "OPEN"),
            ("none", Value::Null, ""),
            ("boolean", json!(true), ""),
        ] {
            assert_eq!(
                serde_json::to_value(store.lookup(id, "").unwrap()).unwrap(),
                json!({"hasAnswer": true, "correctAnswers": answer, "questionType": kind})
            );
        }
        let questions = store.questions(0, None).unwrap();
        assert!(
            questions
                .iter()
                .all(|q| q.created_at == "2026-01-01T00:00:00Z"
                    && q.updated_at == "2026-01-02T00:00:00Z")
        );
        assert_eq!(store.cleanup().unwrap()["deletedCount"], 1);
        drop(store);
        let store = Store::open(directory.path()).unwrap();
        assert_eq!(store.stats().unwrap()["totalQuestions"], 6);
        assert!(store.get("unknown").unwrap().is_none());
        assert_eq!(
            sqlite
                .query_row("SELECT COUNT(*) FROM questions", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            7
        );
    }

    #[test]
    fn failed_import_rolls_back_and_can_be_retried() {
        let directory = tempfile::tempdir().unwrap();
        let sqlite = legacy_db(directory.path());
        sqlite.execute_batch("INSERT INTO questions VALUES ('valid', 'MCQ', '0', 'a', 'a'), ('invalid', 'MCQ', '1', NULL, NULL)").unwrap();
        assert!(Store::open(directory.path()).is_err());
        sqlite
            .execute(
                "UPDATE questions SET created_at='b', updated_at='b' WHERE question_id='invalid'",
                [],
            )
            .unwrap();
        let store = Store::open(directory.path()).unwrap();
        assert_eq!(store.stats().unwrap()["answeredQuestions"], 2);
        assert_eq!(
            store.questions(0, Some(1)).unwrap()[0].question_id,
            "invalid"
        );
    }

    #[test]
    fn simultaneous_submissions_keep_one_answer_and_consistent_indexes() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(directory.path()).unwrap());
        store.lookup("shared", " mcq ").unwrap();
        let barrier = Arc::new(Barrier::new(16));
        let threads: Vec<_> = (0..16)
            .map(|answer| {
                let store = store.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    let won = store.save_answer("shared", "MCQ", json!(answer)).unwrap();
                    let id = format!("unique-{answer}");
                    let value = json!({"text": "line\n\"quoted\"", "choice": answer});
                    assert!(store.save_answer(&id, "MATCH", value.clone()).unwrap());
                    assert_eq!(store.lookup(&id, "").unwrap().correct_answers, value);
                    won
                })
            })
            .collect();
        assert_eq!(
            threads
                .into_iter()
                .filter_map(|thread| thread.join().unwrap().then_some(()))
                .count(),
            1
        );
        assert_eq!(
            store.stats().unwrap(),
            json!({"totalQuestions": 17, "answeredQuestions": 17, "unansweredQuestions": 0})
        );
        assert_eq!(store.questions(0, None).unwrap().len(), 17);
        assert_eq!(store.cleanup().unwrap()["deletedCount"], 0);
        store.lookup("unanswered", "BLANK").unwrap();
        assert_eq!(store.cleanup().unwrap()["deletedCount"], 1);
        let expected = store.lookup("shared", "BLANK").unwrap();
        assert_eq!(expected.question_type, "MCQ");
        drop(store);
        let store = Store::open(directory.path()).unwrap();
        assert_eq!(store.lookup("shared", "").unwrap(), expected);
        assert_eq!(store.stats().unwrap()["totalQuestions"], 17);
        assert!(store.questions(17, Some(10)).unwrap().is_empty());
    }
}
