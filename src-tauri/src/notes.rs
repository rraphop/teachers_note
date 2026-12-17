//! 기록(원문)과 분류 결과 반영
//!
//! 원문은 AI를 기다리지 않고 먼저 저장한다 (status = pending).
//! 분류 결과(Plan)는 한 트랜잭션으로 파생 데이터(관찰·할 일·일정·업무 기록)에 반영한다.

use crate::analysis::{Area, ItemKind};
use crate::classify::{ItemOrigin, Plan, PlanItem, PlanStudent, ReminderSpec};
use crate::error::{AppError, AppResult};
use crate::reminders::{self, TargetKind};
use crate::students;
use crate::util;
use chrono::NaiveDateTime;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MAX_NOTE_CHARS: usize = 20_000;

#[derive(Debug, Clone, Serialize)]
pub struct Chip {
    /// student | task | event | duty | timetable | tt_conflict | tt_change
    pub kind: String,
    pub label: String,
    pub area: Option<String>,
    pub date: Option<String>,
    pub done: bool,
    /// 시간표 반영 기록 id (tt_conflict 의 바꾸기/그대로 두기에 쓴다)
    pub ref_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NoteDto {
    pub id: i64,
    pub raw_text: String,
    pub created_at: String,
    pub updated_at: String,
    pub raw_edited_at: Option<String>,
    pub status: String,
    pub review_available: bool,
    pub status_reason: Option<String>,
    pub summary: Option<String>,
    pub summary_source: Option<String>,
    pub classified_at: Option<String>,
    pub classified_by: Option<String>,
    pub guard_notes: Vec<String>,
    pub unknown_names: Vec<String>,
    pub chips: Vec<Chip>,
    /// 학생 명렬표에 넣은·확인을 기다리는 개인정보
    pub profile: Vec<crate::profile::ProfileChange>,
    /// "이 내용을 어디에 둘까요?" 질문
    pub questions: Vec<crate::profile::NoteQuestion>,
    /// 교사가 직접 옮긴 갈래 ('general' | 'work'). 없으면 AI 분류를 따른다.
    pub track: Option<String>,
    /// 정리된 업무기록인가 (직접 옮겼거나, 할 일·일정·업무·학생 관찰·시간표가 나온 기록)
    pub is_work: bool,
    /// 할 일을 끝내 남긴 완료 기록이면 그 할 일
    pub from_task_id: Option<i64>,
    /// 그 할 일이 나온 원래 기록
    pub ref_note_id: Option<i64>,
}

/// 업무기록 판정: 직접 옮긴 갈래가 우선, 없으면 이 기록에서 나온 항목이 있는지
const IS_WORK_SQL: &str = "(CASE WHEN notes.track='work' THEN 1 WHEN notes.track='general' THEN 0
    WHEN EXISTS (SELECT 1 FROM tasks x WHERE x.note_id=notes.id) OR EXISTS (SELECT 1 FROM events x WHERE x.note_id=notes.id)
      OR EXISTS (SELECT 1 FROM duty_logs x WHERE x.note_id=notes.id) OR EXISTS (SELECT 1 FROM observations x WHERE x.note_id=notes.id)
      OR EXISTS (SELECT 1 FROM tt_entries x WHERE x.note_id=notes.id) THEN 1 ELSE 0 END)";

fn note_cols() -> String {
    format!(
        "id, raw_text, created_at, updated_at, raw_edited_at, status, status_reason, summary, summary_source,
    classified_at, classified_by, guard_notes, unknown_names, track, {IS_WORK_SQL}, from_task_id, ref_note_id, EXISTS(SELECT 1 FROM classification_reviews WHERE note_id=notes.id)"
    )
}

fn map_note(r: &rusqlite::Row) -> rusqlite::Result<NoteDto> {
    let guard: String = r.get(11)?;
    let unknown: String = r.get(12)?;
    Ok(NoteDto {
        id: r.get(0)?,
        raw_text: r.get(1)?,
        created_at: r.get(2)?,
        updated_at: r.get(3)?,
        raw_edited_at: r.get(4)?,
        status: r.get(5)?,
        status_reason: r.get(6)?,
        summary: r.get(7)?,
        summary_source: r.get(8)?,
        classified_at: r.get(9)?,
        classified_by: r.get(10)?,
        guard_notes: serde_json::from_str(&guard).unwrap_or_default(),
        unknown_names: serde_json::from_str(&unknown).unwrap_or_default(),
        chips: vec![],
        profile: vec![],
        questions: vec![],
        track: r.get(13)?,
        is_work: r.get::<_, i64>(14)? != 0,
        from_task_id: r.get(15)?,
        ref_note_id: r.get(16)?,
        review_available: r.get(17)?,
    })
}

fn chips(conn: &Connection, note_id: i64) -> AppResult<Vec<Chip>> {
    let mut out = Vec::new();
    let mut st = conn.prepare(
        "SELECT o.area, s.name, c.label FROM observations o LEFT JOIN students s ON s.id=o.student_id
         LEFT JOIN classes c ON c.id=s.class_id WHERE o.note_id=?1 ORDER BY o.id",
    )?;
    let rows = st.query_map(params![note_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?)))?;
    for row in rows {
        let (area, name, label) = row?;
        let who = match (label, name) {
            (Some(l), Some(n)) => format!("{l} {n}"),
            (None, Some(n)) => n,
            _ => "학생 미지정".to_string(),
        };
        out.push(Chip { kind: "student".into(), label: who, area: Some(area), date: None, done: false, ref_id: None });
    }
    let mut st = conn.prepare("SELECT title, due_date, done FROM tasks WHERE note_id=?1 ORDER BY id")?;
    for row in st.query_map(params![note_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, i64>(2)?)))? {
        let (t, d, done) = row?;
        out.push(Chip { kind: "task".into(), label: t, area: None, date: d, done: done != 0, ref_id: None });
    }
    let mut st = conn.prepare("SELECT title, start_date FROM events WHERE note_id=?1 ORDER BY id")?;
    for row in st.query_map(params![note_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (t, d) = row?;
        out.push(Chip { kind: "event".into(), label: t, area: None, date: Some(d), done: false, ref_id: None });
    }
    let mut st = conn.prepare(
        "SELECT d.name, l.date, l.done FROM duty_logs l LEFT JOIN duties d ON d.id=l.duty_id WHERE l.note_id=?1 ORDER BY l.id",
    )?;
    for row in st.query_map(params![note_id], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, i64>(2)?)))? {
        let (n, d, done) = row?;
        out.push(Chip { kind: "duty".into(), label: n.unwrap_or_else(|| "업무".into()), area: None, date: d, done: done != 0, ref_id: None });
    }
    // 시간표에 반영한 문장
    for e in crate::ttinput::for_note(conn, note_id)? {
        let kind = match (e.kind.as_str(), e.status.as_str()) {
            ("change", _) => "tt_change",
            (_, "conflict") => "tt_conflict",
            _ => "timetable",
        };
        let label = match e.status.as_str() {
            "conflict" => format!("{} — 지금 칸: {}", e.label, e.previous),
            "kept" => format!("{} → 원래 수업 그대로", e.label),
            _ => e.label.clone(),
        };
        out.push(Chip { kind: kind.into(), label, area: None, date: e.date.clone(), done: false, ref_id: Some(e.id) });
    }
    Ok(out)
}

/// 기록 전체가 시간표 문장이라 규칙으로 정리를 끝낸 경우 (AI 분류가 필요 없다)
pub fn mark_rule_classified(conn: &Connection, id: i64, now: NaiveDateTime) -> AppResult<()> {
    let raw: String = conn.query_row("SELECT raw_text FROM notes WHERE id=?1", params![id], |r| r.get(0))?;
    let first = crate::text::sentences(&raw).first().map(|s| crate::text::tidy(s.slice(&raw))).unwrap_or_default();
    let first = crate::classify::strip_leading_when(&first, now.date());
    let now_s = util::fmt_dt(now);
    conn.execute(
        "UPDATE notes SET status='classified', status_reason=NULL, summary=?2, summary_source='extract', classified_at=?3, classified_by='rule',
            updated_at=?3 WHERE id=?1",
        params![id, crate::text::truncate_chars(&first, 60), now_s],
    )?;
    Ok(())
}

pub fn get_note(conn: &Connection, id: i64) -> AppResult<NoteDto> {
    let mut n = conn
        .query_row(&format!("SELECT {} FROM notes WHERE id=?1", note_cols()), params![id], map_note)
        .optional()?
        .ok_or_else(|| AppError::not_found("기록을 찾을 수 없습니다."))?;
    n.chips = chips(conn, id)?;
    (n.profile, n.questions) = crate::profile::for_note(conn, id)?;
    Ok(n)
}

pub fn query_notes(conn: &Connection, where_sql: &str, args: &[&dyn rusqlite::ToSql]) -> AppResult<Vec<NoteDto>> {
    let mut st = conn.prepare(&format!("SELECT {} FROM notes WHERE {where_sql}", note_cols()))?;
    let mut rows = st.query_map(args, map_note)?.collect::<Result<Vec<_>, _>>()?;
    for n in rows.iter_mut() {
        n.chips = chips(conn, n.id)?;
        (n.profile, n.questions) = crate::profile::for_note(conn, n.id)?;
    }
    Ok(rows)
}

/// 원문을 즉시 저장한다. AI 처리 성공 여부와 관계없이 원문은 남는다.
pub fn create_note(conn: &Connection, raw: &str, now: NaiveDateTime) -> AppResult<i64> {
    let text = raw.trim_end();
    if text.trim().is_empty() {
        return Err(AppError::invalid("기록할 내용을 입력해 주세요."));
    }
    if text.chars().count() > MAX_NOTE_CHARS {
        return Err(AppError::invalid(format!("한 번에 {MAX_NOTE_CHARS}자까지 기록할 수 있습니다. 나누어 기록해 주세요.")));
    }
    let now_s = util::fmt_dt(now);
    conn.execute(
        "INSERT INTO notes(raw_text, created_at, updated_at, status) VALUES (?1, ?2, ?2, 'pending')",
        params![text, now_s],
    )?;
    Ok(conn.last_insert_rowid())
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct NoteFilter {
    /// all | unclassified | classified
    #[serde(default)]
    pub status: Option<String>,
    /// general (화면 이름: 기타 기록) | work (정리된 기록) | 없음 (모든 기록)
    #[serde(default)]
    pub track: Option<String>,
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub student_id: Option<i64>,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub offset: Option<i64>,
    /// 기록 화면 검색: 낱말·구마다 원문(또는 요약)에 모두 들어 있는 기록만 (AND)
    #[serde(default)]
    pub terms: Option<Vec<String>>,
}

pub fn list_notes(conn: &Connection, f: &NoteFilter) -> AppResult<Vec<NoteDto>> {
    let mut w: Vec<String> = vec!["1=1".into()];
    let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    match f.status.as_deref() {
        Some("unclassified") => w.push("status IN ('pending','processing','failed')".into()),
        Some("classified") => w.push("status IN ('classified','manual')".into()),
        _ => {}
    }
    match f.track.as_deref() {
        Some("work") => w.push(format!("{IS_WORK_SQL}=1")),
        Some("general") => w.push(format!("{IS_WORK_SQL}=0")),
        _ => {}
    }
    if let Some(d) = util::opt_date(f.date.as_deref())? {
        args.push(Box::new(d));
        w.push(format!("substr(created_at,1,10)=?{}", args.len()));
    }
    if let Some(s) = f.student_id {
        args.push(Box::new(s));
        w.push(format!("id IN (SELECT note_id FROM note_students WHERE student_id=?{})", args.len()));
    }
    for t in f.terms.iter().flatten().map(|t| t.trim()).filter(|t| !t.is_empty()).take(10) {
        args.push(Box::new(crate::search::like_pattern(&t.chars().take(100).collect::<String>())));
        let i = args.len();
        w.push(format!("(raw_text LIKE ?{i} ESCAPE '\\' OR IFNULL(summary,'') LIKE ?{i} ESCAPE '\\')"));
    }
    let limit = f.limit.unwrap_or(100).clamp(1, 500);
    let offset = f.offset.unwrap_or(0).max(0);
    let sql = format!("{} ORDER BY created_at DESC, id DESC LIMIT {limit} OFFSET {offset}", w.join(" AND "));
    let refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
    query_notes(conn, &sql, &refs)
}

pub fn set_status(conn: &Connection, id: i64, status: &str, reason: Option<&str>, now: NaiveDateTime) -> AppResult<()> {
    conn.execute(
        "UPDATE notes SET ai_ticket=NULL, status=?2, status_reason=?3, updated_at=?4 WHERE id=?1",
        params![id, status, reason, util::fmt_dt(now)],
    )?;
    Ok(())
}

/// 교사가 원문을 고친다. 분류 결과는 그대로 두고, 다시 분류할지는 화면에서 묻는다.
pub fn update_raw(conn: &Connection, id: i64, raw: &str, now: NaiveDateTime) -> AppResult<()> {
    let text = raw.trim_end();
    if text.trim().is_empty() {
        return Err(AppError::invalid("원문을 비울 수 없습니다. 기록을 지우려면 삭제를 눌러 주세요."));
    }
    if text.chars().count() > MAX_NOTE_CHARS {
        return Err(AppError::invalid(format!("한 번에 {MAX_NOTE_CHARS}자까지 기록할 수 있습니다.")));
    }
    let now_s = util::fmt_dt(now);
    let n = conn.execute(
        "UPDATE notes SET raw_text=?2, raw_edited_at=?3, updated_at=?3,
        status=CASE WHEN status IN ('processing','pending') THEN 'failed' ELSE status END,
        status_reason=CASE WHEN status IN ('processing','pending') THEN '원문이 수정되었습니다. 다시 분류해 주세요.' ELSE NULL END WHERE id=?1",
        params![id, text, now_s],
    )?;
    if n == 0 {
        return Err(AppError::not_found("기록을 찾을 수 없습니다."));
    }
    Ok(())
}

/// 기록을 일반 기록 / 업무기록으로 직접 옮긴다 (None = AI 분류를 따름). AI가 다시 분류해도 바뀌지 않는다.
pub fn set_track(conn: &Connection, id: i64, track: Option<&str>, now: NaiveDateTime) -> AppResult<()> {
    let track = match track {
        Some("general") => Some("general"),
        Some("work") => Some("work"),
        None => None,
        Some(_) => return Err(AppError::invalid("알 수 없는 기록 갈래입니다.")),
    };
    let n = conn.execute("UPDATE notes SET track=?2, updated_at=?3 WHERE id=?1", params![id, track, util::fmt_dt(now)])?;
    if n == 0 {
        return Err(AppError::not_found("기록을 찾을 수 없습니다."));
    }
    Ok(())
}

pub fn delete_note(conn: &mut Connection, id: i64) -> AppResult<()> {
    let tx = conn.transaction()?;
    reminders::delete_for_note(&tx, id)?;
    tx.execute("DELETE FROM notes WHERE id=?1", params![id])?;
    tx.commit()?;
    Ok(())
}

pub fn raw_and_created(conn: &Connection, id: i64) -> AppResult<(String, NaiveDateTime)> {
    let (raw, created): (String, String) = conn
        .query_row("SELECT raw_text, created_at FROM notes WHERE id=?1", params![id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?
        .ok_or_else(|| AppError::not_found("기록을 찾을 수 없습니다."))?;
    let created = util::parse_dt(&created).ok_or_else(|| AppError::msg("기록 시각 형식이 올바르지 않습니다."))?;
    Ok((raw, created))
}

/// AI가 읽은 원문과 요청이 여전히 유효할 때만 결과를 반영한다.
pub fn active_request(c: &Connection, id: i64, ticket: &str, raw: &str) -> AppResult<bool> {
    Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM notes WHERE id=?1 AND ai_ticket=?2 AND raw_text=?3 AND status='processing')",
        params![id,ticket,raw], |r| r.get(0))?)
}

pub fn review(c: &Connection, id: i64) -> AppResult<Option<Plan>> {
    let json: Option<String> = c.query_row("SELECT plan_json FROM classification_reviews WHERE note_id=?1", [id], |r| r.get(0)).optional()?;
    Ok(json.map(|s| serde_json::from_str(&s)).transpose()?)
}

pub fn save_ai_result(c: &mut Connection, id: i64, plan: &Plan, model: &str, now: NaiveDateTime, remind: &ReminderSpec) -> AppResult<()> {
    // 명렬표 정보와 기존 분류는 교사의 선택 전까지 건드리지 않는다.
    let previous: bool = c.query_row("SELECT classified_at IS NOT NULL FROM notes WHERE id=?1", [id], |r| r.get(0))?;
    if previous || has_user_changes(c,id)? || !plan.profile.is_empty() {
        let tx = c.transaction()?;
        tx.execute("INSERT OR REPLACE INTO classification_reviews(note_id,plan_json) VALUES(?1,?2)", params![id,serde_json::to_string(plan)?])?;
        tx.execute("UPDATE notes SET status=CASE WHEN classified_by='manual' THEN 'manual' ELSE 'classified' END,
            status_reason=NULL, ai_ticket=NULL, updated_at=?2 WHERE id=?1", params![id,util::fmt_dt(now)])?;
        tx.commit()?;
        return Ok(());
    }
    apply_plan(c,id,plan,ApplyMode::Ai { model_id:model },now,remind)
}

/// 파생 데이터가 교사 손을 탔는지 확인한다.
pub fn has_user_changes(conn: &Connection, id: i64) -> AppResult<bool> {
    let n: i64 = conn.query_row(
        "SELECT (SELECT COUNT(*) FROM tasks WHERE note_id=?1 AND (edited=1 OR done=1 OR source='manual'))
              + (SELECT COUNT(*) FROM events WHERE note_id=?1 AND (edited=1 OR source='manual'))
              + (SELECT COUNT(*) FROM duty_logs WHERE note_id=?1 AND (edited=1 OR done=1 OR source='manual'))
              + (SELECT COUNT(*) FROM observations WHERE note_id=?1 AND (edited=1 OR source='manual' OR excluded=1))
              + (SELECT COUNT(*) FROM record_draft_sources ds JOIN observations o ON o.id=ds.observation_id WHERE o.note_id=?1)",
        params![id],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

pub enum ApplyMode<'a> {
    Ai { model_id: &'a str },
    Manual,
}

/// 출처 표시: AI가 찾은 항목은 'ai', 교사가 만든 항목과 교사가 확인해 저장한 규칙 제안은 'manual'
fn source_of(origin: ItemOrigin, mode: &ApplyMode) -> &'static str {
    match (origin, mode) {
        (ItemOrigin::Ai, _) => "ai",
        (ItemOrigin::Rule, ApplyMode::Ai { .. }) => "ai",
        _ => "manual",
    }
}

/// 기존 행은 같은 종류와 같은 기록에서만 다시 사용한다. 미수정 행은 그대로 둔다.
fn update_existing(c: &Connection, previous: &PlanItem, item: &PlanItem, id: i64, now: NaiveDateTime) -> AppResult<()> {
    use crate::schedule;
    if previous == item { return Ok(()); }
    match item.kind {
        ItemKind::Task => schedule::update_task(c,id,&schedule::TaskInput {
            title:item.text.clone(), due_date:item.date.clone(), due_time:item.time.clone(),
            date_expr:item.date_expr.clone(), duty_id:item.duty_id, done:Some(item.done), remind:item.remind.clone()
        },now)?,
        ItemKind::Duty => schedule::update_duty_log(c,id,&schedule::DutyLogInput {
            content:item.text.clone(), date:item.date.clone(), time:item.time.clone(), date_expr:item.date_expr.clone(),
            duty_id:item.duty_id, done:Some(item.done), remind:item.remind.clone()
        },now)?,
        ItemKind::Event => {
            let e = schedule::get_event(c,id)?;
            schedule::update_event(c,id,&schedule::EventInput {
                layer:e.layer, title:item.text.clone(), start_date:item.date.clone().unwrap_or_default(),
                end_date:if e.start_date == e.end_date {None} else {Some(e.end_date)}, time:item.time.clone(),
                date_expr:item.date_expr.clone(), memo:item.memo.clone(), remind:item.remind.clone()
            },now)?;
        }
        _ => {}
    }
    Ok(())
}

fn remove_old(c:&Connection, old:&PlanItem) -> AppResult<()> {
    let Some(id)=old.row_id else {return Ok(())};
    match old.kind {
        ItemKind::Task => crate::schedule::delete_task(c,id)?,
        ItemKind::Event => crate::schedule::delete_event(c,id)?,
        ItemKind::Duty => crate::schedule::delete_duty_log(c,id)?,
        ItemKind::Student => {
            if c.execute("DELETE FROM observations WHERE id=?1 AND excluded=0 AND NOT EXISTS
                (SELECT 1 FROM record_draft_sources WHERE observation_id=?1)",[id])? == 0 {
                return Err(AppError::invalid("참고자료에서 제외했거나 초안에 사용한 관찰입니다. 학생부 자료에서 먼저 확인해 주세요."));
            }
        }
        _ => {}
    }
    Ok(())
}

/// 변경된 항목만 한 트랜잭션에서 반영한다.
pub fn apply_plan(conn: &mut Connection, note_id: i64, plan: &Plan, mode: ApplyMode, now: NaiveDateTime, default_remind: &ReminderSpec) -> AppResult<()> {
    let tx = conn.transaction()?;
    let (_, created) = raw_and_created(&tx, note_id)?;
    let note_date = util::fmt_d(created.date());
    let previous = current_plan(&tx,note_id)?;
    let mut remaining = previous.items;
    tx.execute("DELETE FROM classification_reviews WHERE note_id=?1",[note_id])?;
    // 할 일에 연결했던 학생도 함께 보존한다.
    if !plan.items.iter().any(|i| i.kind==ItemKind::Task && i.row_id.is_some()) {
        tx.execute("DELETE FROM note_students WHERE note_id=?1",[note_id])?;
    } else {
        tx.execute("DELETE FROM note_students WHERE note_id=?1 AND student_id IN
            (SELECT student_id FROM observations WHERE note_id=?1)",[note_id])?;
    }
    let now_s = util::fmt_dt(now);
    let mut unresolved: Vec<String> = plan.unknown_names.clone();
    let mut new_targets: Vec<(TargetKind, i64)> = Vec::new();
    // 한 기록에서 같은 학생·같은 영역의 관찰은 하나로 (내용을 이어 붙인다)
    let mut seen_obs: BTreeMap<(i64, String), i64> = BTreeMap::new();

    for item in &plan.items {
        let source = source_of(item.origin, &mode);
        let edited = item.edited as i64;
        let text = item.text.trim();
        if text.is_empty() {
            continue;
        }
        let existing = if let Some(id) = item.row_id {
            let pos = remaining.iter().position(|p| p.kind==item.kind && p.row_id==Some(id))
                .ok_or_else(|| AppError::invalid("분류 내용이 변경되었습니다. 창을 닫고 다시 열어 주세요."))?;
            let old=remaining.remove(pos);
            if item.kind != ItemKind::Student {
                update_existing(&tx,&old,item,id,now)?;
                if item.kind == ItemKind::Task {
                    link_students(&tx,note_id,&item.students,created,source,&mut unresolved)?;
                }
                continue;
            }
            Some((id,old))
        } else { None };
        let date = util::opt_date(item.date.as_deref())?;
        let time = util::opt_time(item.time.as_deref())?;
        // "5교시 소방 대피 훈련"처럼 시각 대신 교시를 적었으면 그날 일과 시간의 교시 시작 시각을 넣는다
        let time = match (&time, &date, item.kind) {
            (None, Some(d), ItemKind::Task | ItemKind::Event | ItemKind::Duty) => {
                util::parse_d(d).and_then(|d| crate::ttinput::time_from_period_text(&tx, d, text))
            }
            _ => time,
        };
        let spec = item.remind.clone().unwrap_or_else(|| ReminderSpec {
            enabled: date.is_some() && default_remind.enabled,
            ..default_remind.clone()
        });
        let offsets = reminders::offsets_to_json(&spec.offsets);
        let custom = spec.custom_at.as_deref().and_then(util::parse_dt).map(util::fmt_dt);
        match item.kind {
            ItemKind::Student => {
                let observed = date.clone().unwrap_or_else(|| note_date.clone());
                let area = if item.area == Area::None { "none" } else { item.area.as_str() };
                let mut ids: Vec<i64> = Vec::new();
                for ps in &item.students {
                    match students::resolve_plan_student(&tx, ps, created)? {
                        Some(id) => ids.push(id),
                        None => {
                            let label = describe_unresolved(&tx, ps)?;
                            if !unresolved.contains(&label) {
                                unresolved.push(label);
                            }
                        }
                    }
                }
                ids.sort_unstable();
                ids.dedup();
                if ids.is_empty() {
                    // 학생이 없거나 정하지 못했으면 관찰 내용이 사라지지 않도록 '학생 미지정'으로 남긴다
                    ids.push(-1);
                }
                if let Some((id,old)) = existing {
                    let original = old.students.first().and_then(|s|s.student_id).unwrap_or(-1);
                    if !ids.contains(&original) {
                        if tx.query_row("SELECT EXISTS(SELECT 1 FROM record_draft_sources WHERE observation_id=?1)",[id],|r|r.get::<_,bool>(0))? {
                            return Err(AppError::invalid("초안 근거로 사용한 관찰의 학생을 변경할 수 없습니다. 학생부 자료에서 먼저 확인해 주세요."));
                        }
                    }
                    let keep = ids.iter().position(|s| *s==original).unwrap_or(0);
                    let sid=ids.remove(keep);
                    if old!=*item {
                        let subject = if old.area==item.area {None} else {Some(crate::records::infer_subject(&tx,item.area,text,(sid>0).then_some(sid))?)};
                        tx.execute("UPDATE observations SET content=?1,area=?2,student_id=?3,observed_on=?4,
                            subject=coalesce(?5,subject),edited=1,updated_at=?6 WHERE id=?7",
                            params![text,area,(sid>0).then_some(sid),observed,subject,now_s,id])?;
                    }
                    if sid>0 {
                        tx.execute("INSERT OR IGNORE INTO note_students(note_id,student_id,source) VALUES(?1,?2,?3)",params![note_id,sid,source])?;
                    }
                }
                for sid in ids {
                    let sid_opt = if sid > 0 { Some(sid) } else { None };
                    // 교과는 과목, 자유학기는 활동 (원문·내 과목·시간표로)
                    let subject = crate::records::infer_subject(&tx, item.area, text, sid_opt)?;
                    if let Some(&obs_id) = seen_obs.get(&(sid, format!("{area}|{subject}"))).filter(|_| sid > 0) {
                        tx.execute(
                            "UPDATE observations SET content = content || ' ' || ?2 WHERE id=?1 AND instr(content, ?2)=0",
                            params![obs_id, text],
                        )?;
                        continue;
                    }
                    tx.execute(
                        "INSERT INTO observations(note_id, student_id, area, content, observed_on, source, edited, created_at, updated_at, subject)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9)",
                        params![note_id, sid_opt, area, text, observed, source, edited, now_s, subject],
                    )?;
                    if sid > 0 {
                        seen_obs.insert((sid, format!("{area}|{subject}")), tx.last_insert_rowid());
                    }
                    if let Some(s) = sid_opt {
                        tx.execute(
                            "INSERT OR IGNORE INTO note_students(note_id, student_id, source) VALUES (?1, ?2, ?3)",
                            params![note_id, s, source],
                        )?;
                    }
                }
            }
            ItemKind::Task => {
                tx.execute(
                    "INSERT INTO tasks(note_id, duty_id, title, due_date, due_time, date_expr, approximate, done, done_at, source, edited,
                        remind_enabled, remind_offsets, remind_time, remind_custom_at, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?16)",
                    params![
                        note_id,
                        valid_duty(&tx, item.duty_id)?,
                        text,
                        date,
                        time,
                        item.date_expr,
                        item.approximate as i64,
                        item.done as i64,
                        if item.done { Some(now_s.clone()) } else { None },
                        source,
                        edited,
                        spec.enabled as i64,
                        offsets,
                        spec.time,
                        custom,
                        now_s
                    ],
                )?;
                let task_id = tx.last_insert_rowid();
                new_targets.push((TargetKind::Task, task_id));
                if item.done { crate::schedule::sync_done_record(&tx,task_id,now)?; }
                link_students(&tx, note_id, &item.students, created, source, &mut unresolved)?;
            }
            ItemKind::Event => {
                let Some(d) = date.clone() else { continue };
                tx.execute(
                    "INSERT INTO events(layer, note_id, title, start_date, end_date, time, date_expr, memo, source, edited,
                        remind_enabled, remind_offsets, remind_time, remind_custom_at, created_at, updated_at)
                     VALUES ('note', ?1, ?2, ?3, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13)",
                    params![
                        note_id,
                        text,
                        d,
                        time,
                        item.date_expr,
                        item.memo.as_deref().map(str::trim).unwrap_or(""),
                        source,
                        edited,
                        spec.enabled as i64,
                        offsets,
                        spec.time,
                        custom,
                        now_s
                    ],
                )?;
                new_targets.push((TargetKind::Event, tx.last_insert_rowid()));
            }
            ItemKind::Duty => {
                let duty = valid_duty(&tx, item.duty_id)?;
                let spec_enabled = spec.enabled && date.is_some();
                tx.execute(
                    "INSERT INTO duty_logs(note_id, duty_id, content, date, time, date_expr, done, source, edited,
                        remind_enabled, remind_offsets, remind_time, remind_custom_at, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?14)",
                    params![note_id, duty, text, date, time, item.date_expr, item.done as i64, source, edited, spec_enabled as i64, offsets, spec.time, custom, now_s],
                )?;
                new_targets.push((TargetKind::DutyLog, tx.last_insert_rowid()));
            }
            ItemKind::Memo => {}
        }
    }

    for old in &remaining { remove_old(&tx,old)?; }
    // 기록 속 개인정보 → 학생 명렬표, 특이사항 → 질문 (학생부 자료·할 일로는 보내지 않는다)
    crate::profile::apply(&tx, note_id, &plan.profile, &plan.specials, source_of(ItemOrigin::Rule, &mode), created, now, &mut unresolved)?;

    for (k, id) in new_targets {
        reminders::rebuild(&tx, k, id, now)?;
    }

    let (status, by, summary_source) = match mode {
        ApplyMode::Ai { model_id } => ("classified", model_id.to_string(), "ai"),
        ApplyMode::Manual => ("manual", "manual".to_string(), "manual"),
    };
    let summary = plan.summary.trim();
    tx.execute(
        "UPDATE notes SET status=?2, ai_ticket=NULL, status_reason=NULL, summary=?3, summary_source=?4, classified_at=?5, classified_by=?6,
            guard_notes=?7, unknown_names=?8, updated_at=?5 WHERE id=?1",
        params![
            note_id,
            status,
            if summary.is_empty() { None } else { Some(summary) },
            summary_source,
            now_s,
            by,
            serde_json::to_string(&plan.guard_notes)?,
            serde_json::to_string(&unresolved)?
        ],
    )?;
    tx.commit()?;
    Ok(())
}

fn valid_duty(conn: &Connection, duty_id: Option<i64>) -> AppResult<Option<i64>> {
    let Some(id) = duty_id else { return Ok(None) };
    Ok(conn.query_row("SELECT id FROM duties WHERE id=?1", params![id], |r| r.get(0)).optional()?)
}

fn link_students(
    conn: &Connection,
    note_id: i64,
    list: &[PlanStudent],
    created: NaiveDateTime,
    source: &str,
    unresolved: &mut Vec<String>,
) -> AppResult<()> {
    for ps in list {
        match students::resolve_plan_student(conn, ps, created)? {
            Some(id) => {
                conn.execute(
                    "INSERT OR IGNORE INTO note_students(note_id, student_id, source) VALUES (?1, ?2, ?3)",
                    params![note_id, id, source],
                )?;
            }
            None => {
                let label = describe_unresolved(conn, ps)?;
                if !unresolved.contains(&label) {
                    unresolved.push(label);
                }
            }
        }
    }
    Ok(())
}

fn describe_unresolved(conn: &Connection, ps: &PlanStudent) -> AppResult<String> {
    if ps.candidates.len() > 1 {
        let mut labels = Vec::new();
        for c in &ps.candidates {
            if let Ok(l) = students::student_label(conn, *c) {
                labels.push(l);
            }
        }
        return Ok(format!("{} (동명이인: {})", ps.name, labels.join(", ")));
    }
    Ok(match &ps.class_label {
        Some(l) => format!("{l} {}", ps.name),
        None => ps.name.clone(),
    })
}

/// 현재 파생 데이터를 수정 화면용 계획으로 되돌린다.
pub fn current_plan(conn: &Connection, note_id: i64) -> AppResult<Plan> {
    let note = get_note(conn, note_id)?;
    let mut items: Vec<PlanItem> = Vec::new();
    // 한 학생의 한 관찰마다 행 번호를 유지한다. 같은 내용이어도 과목과 제외 여부는 다를 수 있다.
    {
        let mut st=conn.prepare("SELECT o.id,o.content,o.area,o.observed_on,o.source,o.edited,o.student_id,s.name,c.label,s.number
            FROM observations o LEFT JOIN students s ON s.id=o.student_id LEFT JOIN classes c ON c.id=s.class_id
            WHERE o.note_id=?1 ORDER BY o.id")?;
        let mut rows=st.query([note_id])?;
        while let Some(r)=rows.next()? {
            let mut students=Vec::new();
            if let Some(sid)=r.get::<_,Option<i64>>(6)? {
                students.push(PlanStudent{student_id:Some(sid),name:r.get(7)?,class_label:r.get(8)?,number:r.get(9)?,candidates:vec![]});
            }
            items.push(PlanItem{
                row_id:Some(r.get(0)?),kind:ItemKind::Student,text:r.get(1)?,students,area:Area::parse(&r.get::<_,String>(2)?),
                date:Some(r.get(3)?),origin:if r.get::<_,String>(4)?=="manual"{ItemOrigin::Manual}else{ItemOrigin::Ai},
                edited:r.get(5)?,duty_id:None,time:None,date_expr:None,approximate:false,remind:None,done:false,memo:None
            });
        }
    }
    for t in crate::schedule::query_tasks(conn, "note_id=?1 ORDER BY id", &[&note_id])? {
        items.push(PlanItem {
            row_id: Some(t.id),
            kind: ItemKind::Task,
            text: t.title,
            students: vec![],
            area: Area::None,
            duty_id: t.duty_id,
            date: t.due_date,
            time: t.due_time,
            date_expr: t.date_expr,
            approximate: t.approximate,
            remind: Some(t.remind),
            origin: if t.source == "manual" { ItemOrigin::Manual } else { ItemOrigin::Ai },
            done: t.done,
            edited: t.edited,
            memo: None,
        });
    }
    for e in crate::schedule::query_events(conn, "note_id=?1 ORDER BY id", &[&note_id])? {
        items.push(PlanItem {
            row_id: Some(e.id),
            kind: ItemKind::Event,
            text: e.title,
            students: vec![],
            area: Area::None,
            duty_id: None,
            date: Some(e.start_date),
            time: e.time,
            date_expr: e.date_expr,
            approximate: false,
            remind: Some(e.remind),
            origin: if e.source == "manual" { ItemOrigin::Manual } else { ItemOrigin::Ai },
            done: false,
            edited: e.edited,
            memo: (!e.memo.trim().is_empty()).then(|| e.memo.clone()),
        });
    }
    for d in crate::schedule::query_duty_logs(conn, "note_id=?1 ORDER BY id", &[&note_id])? {
        items.push(PlanItem {
            row_id: Some(d.id),
            kind: ItemKind::Duty,
            text: d.content,
            students: vec![],
            area: Area::None,
            duty_id: d.duty_id,
            date: d.date,
            time: d.time,
            date_expr: d.date_expr,
            approximate: false,
            remind: Some(d.remind),
            origin: if d.source == "manual" { ItemOrigin::Manual } else { ItemOrigin::Ai },
            done: d.done,
            edited: d.edited,
            memo: None,
        });
    }
    // 명렬표에 넣은(또는 확인을 기다리는) 개인정보와 특이사항 질문도 계획으로 되돌린다
    let (changes, questions) = crate::profile::for_note(conn, note_id)?;
    let ps = |sid: i64| -> PlanStudent {
        let s = crate::students::get_student(conn, sid).ok();
        PlanStudent {
            student_id: Some(sid),
            name: s.as_ref().map(|s| s.name.clone()).unwrap_or_default(),
            class_label: s.as_ref().and_then(|s| s.class_label.clone()),
            number: s.as_ref().and_then(|s| s.number),
            candidates: vec![],
        }
    };
    let profile = changes
        .iter()
        .map(|c| crate::profile::ProfileItem { field: c.field.clone(), value: c.new_value.clone(), relation: c.relation.clone(), student: ps(c.student_id), text: String::new() })
        .collect();
    let specials = questions
        .iter()
        .filter_map(|q| q.student_id.map(|sid| crate::profile::SpecialItem { text: q.text.clone(), student: ps(sid), area: q.area.clone() }))
        .collect();
    Ok(Plan {
        summary: note.summary.unwrap_or_default(),
        items,
        guard_notes: note.guard_notes,
        unknown_names: note.unknown_names,
        profile,
        specials,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::{self, Ctx};
    use crate::db::Db;

    fn now() -> NaiveDateTime {
        util::parse_dt("2026-09-29T10:15:00").unwrap()
    }
    fn spec() -> ReminderSpec {
        ReminderSpec { enabled: true, offsets: vec![1], time: "08:30".into(), custom_at: None }
    }

    #[test]
    fn edit_preserves_draft_evidence_and_completion() {
        let db=Db::open_in_memory().unwrap();
        let mut c=db.lock();
        let id=create_note(&c,"수업 기록",now()).unwrap();
        c.execute_batch("INSERT INTO students(name,created_at,updated_at) VALUES ('가상','x','x');
            INSERT INTO observations(note_id,student_id,area,content,observed_on,source,created_at,updated_at,subject,excluded)
            VALUES(1,1,'subject','발표','2026-09-29','ai','x','x','과학',1),(1,1,'subject','발표','2026-09-29','ai','x','x','영어',0);
            INSERT INTO record_drafts(student_id,area,body,generated_by,reviewed,created_at,updated_at,subject)
            VALUES(1,'subject','최종안','manual',1,'x','x','영어');
            INSERT INTO record_draft_sources VALUES(1,2);
            INSERT INTO tasks(note_id,title,done,done_at,source,created_at,updated_at,remind_enabled,due_date)
            VALUES(1,'직접 수정',1,'2026-09-28T09:00:00','manual','x','x',1,'2026-10-16')").unwrap();
        let mut p=current_plan(&c,id).unwrap();
        assert_eq!(p.items.len(),3);
        p.summary="교사가 수정한 요약".into();
        p.items[1].text="영어 발표".into();
        apply_plan(&mut c,id,&p,ApplyMode::Manual,now(),&spec()).unwrap();
        save_ai_result(&mut c,id,&Plan::default(),"test",now(),&spec()).unwrap();
        assert!(review(&c,id).unwrap().is_some());
        assert_eq!(current_plan(&c,id).unwrap().summary,p.summary);
        assert_eq!(c.query_row("SELECT subject || excluded FROM observations WHERE id=1",[],|r|r.get::<_,String>(0)).unwrap(),"과학1");
        assert_eq!(c.query_row("SELECT o.subject || o.content FROM observations o JOIN record_draft_sources d ON d.observation_id=o.id WHERE d.draft_id=1",[],|r|r.get::<_,String>(0)).unwrap(),"영어영어 발표");
        let task=crate::schedule::get_task(&c,1).unwrap();
        assert!(task.done && task.remind.enabled && task.title=="직접 수정");
        assert_eq!(task.done_at.as_deref(),Some("2026-09-28T09:00:00"));
        assert!(apply_plan(&mut c,id,&Plan::default(),ApplyMode::Manual,now(),&spec()).is_err());
        assert_eq!(current_plan(&c,id).unwrap().items.len(),3);
    }

    #[test]
    fn stale_result_and_roster_require_review() {
        let db=Db::open_in_memory().unwrap();
        let mut c=db.lock();
        let raw="2-1 홍길동 OO중 전학예정";
        let id=create_note(&c,raw,now()).unwrap();
        c.execute("UPDATE notes SET status='processing',ai_ticket='a'",[]).unwrap();
        assert!(active_request(&c,id,"a",raw).unwrap());
        let p=classify::rule_plan(raw,&Ctx{today:now().date(),roster:&[],duties:&[]});
        assert!(!p.profile.is_empty());
        save_ai_result(&mut c,id,&p,"test",now(),&spec()).unwrap();
        assert!(review(&c,id).unwrap().is_some());
        assert_eq!(c.query_row("SELECT count(*) FROM students",[],|r|r.get::<_,i64>(0)).unwrap(),0);
        assert_eq!(c.query_row("SELECT count(*) FROM tasks",[],|r|r.get::<_,i64>(0)).unwrap(),0);
        c.execute("UPDATE notes SET status='processing',ai_ticket='b'",[]).unwrap();
        update_raw(&c,id,"전학 취소",now()).unwrap();
        assert!(!active_request(&c,id,"b",raw).unwrap());
        assert!(review(&c,id).unwrap().is_none());
        update_raw(&c,id,raw,now()).unwrap();
        assert!(!active_request(&c,id,"b",raw).unwrap());
        apply_plan(&mut c,id,&p,ApplyMode::Manual,now(),&spec()).unwrap();
        assert_eq!(c.query_row("SELECT count(*) FROM students WHERE remark LIKE '%전학 예정%'",[],|r|r.get::<_,i64>(0)).unwrap(),1);
    }

    #[test]
    fn raw_saved_first_and_survives_failure() {
        let db = Db::open_in_memory().unwrap();
        let c = db.lock();
        let id = create_note(&c, "오늘 3교시 2-1 홍길동 지각.", now()).unwrap();
        set_status(&c, id, "failed", Some("AI 모델이 아직 설치되지 않았습니다."), now()).unwrap();
        let n = get_note(&c, id).unwrap();
        assert_eq!(n.raw_text, "오늘 3교시 2-1 홍길동 지각.");
        assert_eq!(n.status, "failed");
        assert!(n.status_reason.unwrap().contains("설치"));
        assert!(create_note(&c, "   ", now()).is_err());
        let un = list_notes(&c, &NoteFilter { status: Some("unclassified".into()), ..Default::default() }).unwrap();
        assert_eq!(un.len(), 1);
    }

    #[test]
    fn search_terms_must_all_appear() {
        let db = Db::open_in_memory().unwrap();
        let c = db.lock();
        create_note(&c, "2-1 홍길동 보호자 연락함", now()).unwrap();
        create_note(&c, "홍길동 수업 중 발표. 보호자 상담은 다음 주", now()).unwrap();
        create_note(&c, "학년 협의회 자료 준비 100%", now()).unwrap();
        let find = |terms: &[&str]| -> Vec<String> {
            let f = NoteFilter { terms: Some(terms.iter().map(|t| t.to_string()).collect()), ..Default::default() };
            let mut v: Vec<String> = list_notes(&c, &f).unwrap().into_iter().map(|n| n.raw_text).collect();
            v.sort();
            v
        };
        assert_eq!(find(&["홍길동"]).len(), 2);
        // 낱말 두 개: 둘 다 들어 있으면 (붙어 있지 않아도)
        assert_eq!(find(&["홍길동", "상담"]), vec!["홍길동 수업 중 발표. 보호자 상담은 다음 주".to_string()]);
        // 구 하나: 그 구 그대로 있는 기록만
        assert_eq!(find(&["보호자 연락"]), vec!["2-1 홍길동 보호자 연락함".to_string()]);
        assert!(find(&["홍길동", "협의회"]).is_empty());
        // %·_ 는 글자 그대로
        assert_eq!(find(&["100%"]).len(), 1);
        assert!(find(&["_"]).is_empty());
        assert_eq!(find(&["  "]).len(), 3, "빈 낱말은 무시");
    }

    #[test]
    fn apply_rule_plan_scenario_a_and_roundtrip() {
        let db = Db::open_in_memory().unwrap();
        let mut c = db.lock();
        let raw = "오늘 3교시 2-1 홍길동 지각. 담임에게 알리고 금요일까지 보호자 연락.";
        let id = create_note(&c, raw, now()).unwrap();
        let plan = classify::rule_plan(raw, &Ctx { today: now().date(), roster: &[], duties: &[] });
        apply_plan(&mut c, id, &plan, ApplyMode::Manual, now(), &spec()).unwrap();
        let n = get_note(&c, id).unwrap();
        assert_eq!(n.status, "manual");
        assert!(n.chips.iter().any(|ch| ch.kind == "student" && ch.label == "2-1 홍길동" && ch.area.as_deref() == Some("attendance")));
        assert!(n.chips.iter().any(|ch| ch.kind == "task" && ch.label == "보호자 연락" && ch.date.as_deref() == Some("2026-10-02")));
        // 학생이 자동 등록되고 관찰이 출결 영역에 연결된다
        let sid: i64 = c.query_row("SELECT id FROM students WHERE name='홍길동'", [], |r| r.get(0)).unwrap();
        let area: String = c.query_row("SELECT area FROM observations WHERE student_id=?1", params![sid], |r| r.get(0)).unwrap();
        assert_eq!(area, "attendance");
        // 알림 예약: 10/1 08:30
        let fire: String = c
            .query_row("SELECT r.fire_at FROM reminders r JOIN tasks t ON t.id=r.target_id WHERE r.target_kind='task' AND t.title='보호자 연락'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fire, "2026-10-01T08:30:00");
        // 현재 분류를 계획으로 되돌려 다시 저장해도 같은 결과 (학생 중복 생성 없음)
        let mut p2 = current_plan(&c, id).unwrap();
        for it in p2.items.iter_mut() {
            if it.kind == ItemKind::Task && it.text == "보호자 연락" {
                it.date = Some("2026-10-09".into());
                it.date_expr = Some("다음 주 금요일".into());
                it.edited = true;
            }
        }
        apply_plan(&mut c, id, &p2, ApplyMode::Manual, now(), &spec()).unwrap();
        let students: i64 = c.query_row("SELECT COUNT(*) FROM students", [], |r| r.get(0)).unwrap();
        assert_eq!(students, 1);
        let due: String = c.query_row("SELECT due_date FROM tasks WHERE title='보호자 연락'", [], |r| r.get(0)).unwrap();
        assert_eq!(due, "2026-10-09");
        let fire: String = c
            .query_row("SELECT r.fire_at FROM reminders r JOIN tasks t ON t.id=r.target_id WHERE r.target_kind='task' AND t.title='보호자 연락'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fire, "2026-10-08T08:30:00");
        let reminders_total: i64 = c.query_row("SELECT COUNT(*) FROM reminders", [], |r| r.get(0)).unwrap();
        assert_eq!(reminders_total, 1, "이전 예약이 정리되어야 한다");
        // 삭제하면 파생 데이터와 예약이 함께 사라진다
        delete_note(&mut c, id).unwrap();
        let left: i64 = c.query_row("SELECT (SELECT COUNT(*) FROM tasks)+(SELECT COUNT(*) FROM observations)+(SELECT COUNT(*) FROM reminders)", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn general_and_work_tracks() {
        let db = Db::open_in_memory().unwrap();
        let mut c = db.lock();
        let ctx = Ctx { today: now().date(), roster: &[], duties: &[] };
        let work_raw = "금요일까지 결석계 받기";
        let general_raw = "OO중 교무부장 연락옴";
        let w = create_note(&c, work_raw, now()).unwrap();
        let g = create_note(&c, general_raw, now()).unwrap();
        apply_plan(&mut c, w, &classify::rule_plan(work_raw, &ctx), ApplyMode::Manual, now(), &spec()).unwrap();
        apply_plan(&mut c, g, &classify::rule_plan(general_raw, &ctx), ApplyMode::Manual, now(), &spec()).unwrap();
        let ids = |c: &Connection, track: &str| -> Vec<i64> {
            list_notes(c, &NoteFilter { track: Some(track.into()), ..Default::default() }).unwrap().iter().map(|n| n.id).collect()
        };
        assert_eq!(ids(&c, "work"), vec![w]);
        assert_eq!(ids(&c, "general"), vec![g], "항목이 없는 기록은 일반 기록");
        assert!(get_note(&c, w).unwrap().is_work);
        // 직접 옮기면 다시 분류해도 그대로
        set_track(&c, g, Some("work"), now()).unwrap();
        set_track(&c, w, Some("general"), now()).unwrap();
        apply_plan(&mut c, w, &classify::rule_plan(work_raw, &ctx), ApplyMode::Manual, now(), &spec()).unwrap();
        assert_eq!(ids(&c, "work"), vec![g]);
        assert_eq!(ids(&c, "general"), vec![w]);
        assert_eq!(get_note(&c, g).unwrap().track.as_deref(), Some("work"));
        assert!(set_track(&c, g, Some("other"), now()).is_err());
        set_track(&c, w, None, now()).unwrap();
        assert!(get_note(&c, w).unwrap().is_work, "자동으로 되돌리면 AI 분류를 따른다");
    }
    #[test]
    fn one_observation_per_student_and_area() {
        let db = Db::open_in_memory().unwrap();
        let mut c = db.lock();
        let raw = "1-1 전우치 수업 중 잠. 전우치 수업 중 휴대폰 사용. 전우치 청소 당번 성실함.";
        let id = create_note(&c, raw, now()).unwrap();
        let roster = vec![crate::analysis::RosterEntry { id: 0, name: String::new(), class_label: Some("1-1".into()), number: None }];
        let plan = classify::rule_plan(raw, &Ctx { today: now().date(), roster: &roster, duties: &[] });
        apply_plan(&mut c, id, &plan, ApplyMode::Manual, now(), &spec()).unwrap();
        let rows: Vec<(String, String)> = {
            let mut st = c.prepare("SELECT area, content FROM observations WHERE note_id=?1 ORDER BY id").unwrap();
            st.query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap()
        };
        let subject: Vec<&(String, String)> = rows.iter().filter(|(a, _)| a == "subject").collect();
        assert_eq!(subject.len(), 1, "같은 학생·같은 영역은 한 번만: {rows:?}");
        assert!(subject[0].1.contains("잠") && subject[0].1.contains("휴대폰"), "{rows:?}");
        assert_eq!(rows.iter().filter(|(a, _)| a == "behavior").count(), 1, "다른 영역은 따로: {rows:?}");
    }
    #[test]
    fn personal_info_goes_to_roster_not_records() {
        let db = Db::open_in_memory().unwrap();
        let mut c = db.lock();
        let sid = crate::students::create_student(&c, &crate::students::StudentInput { name: "홍길동".into(), class_label: Some("1-1".into()), number: Some(1), memo: None }, now()).unwrap();
        let roster = crate::students::roster(&c).unwrap();
        let ctx = Ctx { today: now().date(), roster: &roster, duties: &[] };
        let run = |c: &mut Connection, raw: &str| -> i64 {
            let id = create_note(c, raw, now()).unwrap();
            let plan = classify::rule_plan(raw, &ctx);
            apply_plan(c, id, &plan, ApplyMode::Manual, now(), &spec()).unwrap();
            id
        };
        // 주소·전화번호·보호자 연락처·생일은 명렬표로, 학생부 자료·할 일로는 가지 않는다
        let n1 = run(&mut c, "홍길동 주소 OO시 OO구 OO로 12");
        let n2 = run(&mut c, "홍길동 전화번호 010-1234-5678");
        run(&mut c, "홍길동 어머니 연락처 010-9876-5432");
        run(&mut c, "홍길동 생일 3월 5일");
        let s = crate::students::get_student(&c, sid).unwrap();
        assert_eq!((s.address.as_str(), s.phone.as_str(), s.birthday.as_deref()), ("OO시 OO구 OO로 12", "010-1234-5678", Some("03-05")));
        assert_eq!(s.contacts.iter().map(|x| (x.relation.as_str(), x.phone.as_str())).collect::<Vec<_>>(), vec![("모", "010-9876-5432")]);
        assert_eq!(s.guardian_phone, "010-9876-5432", "예전 칸은 첫 연락처로 맞춘다");
        let obs: i64 = c.query_row("SELECT COUNT(*) FROM observations", [], |r| r.get(0)).unwrap();
        let tasks: i64 = c.query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get(0)).unwrap();
        assert_eq!((obs, tasks), (0, 0), "개인정보는 학생부 자료·할 일로 보내지 않는다");
        let note = get_note(&c, n1).unwrap();
        assert_eq!(note.profile.iter().map(|p| (p.field_label.as_str(), p.status.as_str())).collect::<Vec<_>>(), vec![("주소", "applied")]);
        // 이미 값이 있으면 덮어쓰지 않고 확인을 기다린다 → 받아들이면 바뀌고 이력이 남는다
        let n5 = run(&mut c, "홍길동 주소 OO시 OO구 새길 34");
        assert_eq!(crate::students::get_student(&c, sid).unwrap().address, "OO시 OO구 OO로 12");
        let pending = get_note(&c, n5).unwrap().profile;
        assert_eq!((pending[0].status.as_str(), pending[0].old_value.as_str(), pending[0].new_value.as_str()), ("pending", "OO시 OO구 OO로 12", "OO시 OO구 새길 34"));
        assert_eq!(crate::profile::pending_count(&c).unwrap(), 1);
        crate::profile::resolve_change(&c, pending[0].id, true, None, now()).unwrap();
        assert_eq!(crate::students::get_student(&c, sid).unwrap().address, "OO시 OO구 새길 34");
        assert_eq!(crate::profile::pending_count(&c).unwrap(), 0);
        // 같은 관계의 새 번호는 추가하지 않고 확인, 다른 관계는 4개까지 추가
        run(&mut c, "홍길동 아버지 010-1111-1111");
        run(&mut c, "홍길동 할머니 010-2222-2222");
        run(&mut c, "홍길동 삼촌 010-3333-3333");
        assert_eq!(crate::profile::contacts(&c, sid).unwrap().len(), 4);
        let n9 = run(&mut c, "홍길동 이모 010-4444-4444");
        let full = get_note(&c, n9).unwrap().profile;
        assert!(full[0].status == "pending" && full[0].target_id.is_none() && full[0].contacts.len() == 4, "4개가 찼으면 바꿀 것을 묻는다");
        let replace = full[0].contacts[3].id;
        crate::profile::resolve_change(&c, full[0].id, true, Some(replace), now()).unwrap();
        let list = crate::profile::contacts(&c, sid).unwrap();
        assert_eq!(list.iter().map(|x| x.relation.as_str()).collect::<Vec<_>>(), vec!["모", "부", "조모", "이모"]);
        let n10 = run(&mut c, "홍길동 어머니 010-5555-5555");
        let same = get_note(&c, n10).unwrap().profile;
        assert_eq!((same[0].status.as_str(), same[0].old_value.as_str()), ("pending", "010-9876-5432"), "같은 관계는 기존 → 새 값 확인");
        // 그 사이 다른 확인으로 연락처를 바꿔도(연락처 id 유지) 기다리던 '모' 확인은 그대로 된다
        let n11 = run(&mut c, "홍길동 고모 010-6666-6666");
        let full2 = get_note(&c, n11).unwrap().profile;
        let ids_before: Vec<i64> = crate::profile::contacts(&c, sid).unwrap().iter().map(|x| x.id).collect();
        crate::profile::resolve_change(&c, full2[0].id, true, Some(full2[0].contacts[1].id), now()).unwrap();
        let ids_after: Vec<i64> = crate::profile::contacts(&c, sid).unwrap().iter().map(|x| x.id).collect();
        assert_eq!(ids_after, ids_before, "연락처를 바꿔도 id 는 그대로");
        crate::profile::resolve_change(&c, same[0].id, true, None, now()).unwrap();
        let list = crate::profile::contacts(&c, sid).unwrap();
        assert_eq!(
            list.iter().map(|x| (x.relation.as_str(), x.phone.as_str())).collect::<Vec<_>>(),
            vec![("모", "010-5555-5555"), ("고모", "010-6666-6666"), ("조모", "010-2222-2222"), ("이모", "010-4444-4444")]
        );
        let hist = crate::profile::history(&c, sid).unwrap();
        assert!(hist.len() >= 10 && hist[0].id > hist[1].id, "학생별 변경 이력은 최근 것부터");
        // 같은 기록을 다시 분류해도 두 번 넣지 않는다
        let again = classify::rule_plan("홍길동 전화번호 010-1234-5678", &ctx);
        apply_plan(&mut c, n2, &again, ApplyMode::Manual, now(), &spec()).unwrap();
        let applied: i64 = c.query_row("SELECT COUNT(*) FROM profile_changes WHERE note_id=?1 AND status='applied'", params![n2], |r| r.get(0)).unwrap();
        assert_eq!(applied, 1);
        // 특이사항으로 보이는 내용은 묻고, 답에 따라 학생부 자료 또는 명렬표 특이사항으로
        let q1 = run(&mut c, "홍길동 수업 중 자주 어지러움 호소");
        let qs = get_note(&c, q1).unwrap().questions;
        assert_eq!((qs.len(), qs[0].status.as_str()), (1, "pending"));
        let obs: i64 = c.query_row("SELECT COUNT(*) FROM observations WHERE note_id=?1", params![q1], |r| r.get(0)).unwrap();
        assert_eq!(obs, 0, "답하기 전에는 학생부 자료로 보내지 않는다");
        crate::profile::answer_question(&c, qs[0].id, "roster", now()).unwrap();
        assert!(crate::students::get_student(&c, sid).unwrap().memo.contains("어지러움"));
        crate::profile::answer_question(&c, qs[0].id, "record", now()).unwrap();
        assert!(!crate::students::get_student(&c, sid).unwrap().memo.contains("어지러움"), "나중에 바꾸면 명렬표에서는 빠진다");
        let obs: i64 = c.query_row("SELECT COUNT(*) FROM observations WHERE note_id=?1", params![q1], |r| r.get(0)).unwrap();
        assert_eq!(obs, 1);
    }
    #[test]
    fn group_observation_without_student_is_kept() {
        let db = Db::open_in_memory().unwrap();
        let mut c = db.lock();
        let raw = "학생들이 수업 중 손장난을 했고 지적을 받았습니다.";
        let id = create_note(&c, raw, now()).unwrap();
        let plan = classify::rule_plan(raw, &Ctx { today: now().date(), roster: &[], duties: &[] });
        apply_plan(&mut c, id, &plan, ApplyMode::Manual, now(), &spec()).unwrap();
        let (sid, area): (Option<i64>, String) = c.query_row("SELECT student_id, area FROM observations", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert!(sid.is_none());
        assert_eq!(area, "subject");
        let tasks: i64 = c.query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get(0)).unwrap();
        assert_eq!(tasks, 0);
    }
}
