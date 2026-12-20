//! In-memory view of the whole evaluations dataset.
//!
//! The dataset is small (~13k sections), so it is loaded from Postgres once and
//! refreshed periodically. Every "rich" endpoint (course detail, instructors,
//! departments, search, site stats) is served from this snapshot, which keeps
//! the aggregation logic in Rust instead of in large SQL statements.

use serde::Serialize;
use sqlx::{FromRow, Pool, Postgres};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

const REFRESH_AFTER: Duration = Duration::from_secs(10 * 60);

/// Midpoints of the 11 "hours per week outside class" buckets
/// (0-1, 2-3, ..., 18-19, 20+).
const HOURS_WEIGHTS: [f64; 11] = [0.5, 2.5, 4.5, 6.5, 8.5, 10.5, 12.5, 14.5, 16.5, 18.5, 21.0];
/// The 2023 SET form used 4 coarse hour buckets.
const LEGACY_HOURS_WEIGHTS: [f64; 4] = [0.0, 5.0, 10.0, 15.0];

#[derive(FromRow)]
struct SectionRow {
    sid: i32,
    section_name: String,
    enrollment: i32,
    responses: i32,
    class_helped_understanding: Vec<i32>,
    assignments_helped_understanding: Vec<i32>,
    fair_exams: Vec<i32>,
    timely_feedback: Vec<i32>,
    developed_understanding: Vec<i32>,
    engaging: Vec<i32>,
    communication: Vec<i32>,
    help_opportunities: Vec<i32>,
    effective_methods: Vec<i32>,
    timeliness: Vec<i32>,
    welcoming: Vec<i32>,
    materials: Vec<i32>,
    hours: Vec<i32>,
    expected_grades: Vec<i32>,
    actual_grades: Vec<i32>,
    course_code: String,
    term_id: i32,
    instructor_id: i32,
}

#[derive(FromRow)]
struct CourseRow {
    code: String,
    name: String,
    unit_id: i32,
}

#[derive(FromRow)]
struct NamedRow {
    id: i32,
    name: String,
}

pub struct Section {
    pub sid: i32,
    pub section: String,
    pub enrollment: i32,
    pub responses: i32,
    /// 11 questions x [strongly agree, agree, neutral, disagree, strongly disagree, n/a]
    pub ratings: Vec<Vec<i32>>,
    /// [always, usually, sometimes, seldom, never]
    pub attendance: Vec<i32>,
    /// 11 buckets (2024+) or 4 buckets (2023 form)
    pub hours: Vec<i32>,
    /// [A, B, C, D, F, P, NP] (may be empty)
    pub expected_grades: Vec<i32>,
    /// [A, B, C, D, F, P, NP]
    pub actual_grades: Vec<i32>,
    pub course_code: String,
    pub term_id: i32,
    pub instructor_id: i32,
    /// Index into `Dataset::grade_groups`.
    pub grade_group: usize,
}

/// A distinct "grades received" report. UCSD frequently reports one grade
/// distribution for a whole course offering, copying it to every section, so
/// identical (course, term, grades) arrays are counted once.
pub struct GradeGroup {
    pub sections: Vec<usize>,
    pub instructors: HashSet<i32>,
}

pub struct Course {
    pub code: String,
    pub name: String,
    pub unit_id: i32,
    pub sections: Vec<usize>,
}

pub struct Dataset {
    pub sections: Vec<Section>,
    pub grade_groups: Vec<GradeGroup>,
    pub courses: HashMap<String, Course>,
    pub units: HashMap<i32, String>,
    pub terms: HashMap<i32, String>,
    pub instructors: HashMap<i32, String>,
    pub by_instructor: HashMap<i32, Vec<usize>>,
    pub by_unit: HashMap<i32, Vec<usize>>,
    pub loaded_at: Instant,
}

static CACHE: RwLock<Option<Arc<Dataset>>> = RwLock::const_new(None);

/// Returns the current snapshot, (re)loading it from the database if needed.
pub async fn dataset(pool: &Pool<Postgres>) -> Result<Arc<Dataset>, sqlx::Error> {
    if let Some(ds) = CACHE.read().await.as_ref() {
        if ds.loaded_at.elapsed() < REFRESH_AFTER {
            return Ok(ds.clone());
        }
    }
    let mut guard = CACHE.write().await;
    if let Some(ds) = guard.as_ref() {
        if ds.loaded_at.elapsed() < REFRESH_AFTER {
            return Ok(ds.clone());
        }
    }
    match load(pool).await {
        Ok(ds) => {
            let ds = Arc::new(ds);
            *guard = Some(ds.clone());
            Ok(ds)
        }
        // Keep serving a stale snapshot rather than failing outright.
        Err(e) => guard.as_ref().cloned().ok_or(e),
    }
}

async fn load(pool: &Pool<Postgres>) -> Result<Dataset, sqlx::Error> {
    let rows: Vec<SectionRow> = sqlx::query_as("SELECT * FROM evaluations ORDER BY sid")
        .fetch_all(pool)
        .await?;
    let course_rows: Vec<CourseRow> = sqlx::query_as("SELECT code, name, unit_id FROM courses")
        .fetch_all(pool)
        .await?;
    let units: Vec<NamedRow> = sqlx::query_as("SELECT id, name FROM units")
        .fetch_all(pool)
        .await?;
    let terms: Vec<NamedRow> = sqlx::query_as("SELECT id, name FROM terms")
        .fetch_all(pool)
        .await?;
    let instructors: Vec<NamedRow> = sqlx::query_as("SELECT id, name FROM instructors")
        .fetch_all(pool)
        .await?;

    let mut courses: HashMap<String, Course> = course_rows
        .into_iter()
        .map(|c| {
            (
                c.code.clone(),
                Course {
                    code: c.code,
                    name: c.name,
                    unit_id: c.unit_id,
                    sections: Vec::new(),
                },
            )
        })
        .collect();

    let mut sections = Vec::with_capacity(rows.len());
    let mut grade_groups: Vec<GradeGroup> = Vec::new();
    let mut group_index: HashMap<(String, i32, Vec<i32>), usize> = HashMap::new();
    let mut by_instructor: HashMap<i32, Vec<usize>> = HashMap::new();
    let mut by_unit: HashMap<i32, Vec<usize>> = HashMap::new();

    for row in rows {
        let idx = sections.len();
        let key = (row.course_code.clone(), row.term_id, row.actual_grades.clone());
        let group = *group_index.entry(key).or_insert_with(|| {
            grade_groups.push(GradeGroup {
                sections: Vec::new(),
                instructors: HashSet::new(),
            });
            grade_groups.len() - 1
        });
        grade_groups[group].sections.push(idx);
        grade_groups[group].instructors.insert(row.instructor_id);

        by_instructor.entry(row.instructor_id).or_default().push(idx);
        if let Some(course) = courses.get_mut(&row.course_code) {
            course.sections.push(idx);
            by_unit.entry(course.unit_id).or_default().push(idx);
        }

        sections.push(Section {
            sid: row.sid,
            section: row.section_name,
            enrollment: row.enrollment,
            responses: row.responses,
            ratings: vec![
                row.class_helped_understanding,
                row.assignments_helped_understanding,
                row.fair_exams,
                row.timely_feedback,
                row.developed_understanding,
                row.engaging,
                row.communication,
                row.help_opportunities,
                row.effective_methods,
                row.timeliness,
                row.welcoming,
            ],
            attendance: row.materials,
            hours: row.hours,
            expected_grades: row.expected_grades,
            actual_grades: row.actual_grades,
            course_code: row.course_code,
            term_id: row.term_id,
            instructor_id: row.instructor_id,
            grade_group: group,
        });
    }

    Ok(Dataset {
        sections,
        grade_groups,
        courses,
        units: units.into_iter().map(|u| (u.id, u.name)).collect(),
        terms: terms.into_iter().map(|t| (t.id, t.name)).collect(),
        instructors: instructors.into_iter().map(|i| (i.id, i.name)).collect(),
        by_instructor,
        by_unit,
        loaded_at: Instant::now(),
    })
}

// ---------------------------------------------------------------------------
// Terms

/// Sort key for a term name such as "Summer Session II 2025".
pub fn term_order(name: &str) -> i32 {
    let year: i32 = name
        .split_whitespace()
        .filter_map(|w| w.parse().ok())
        .next_back()
        .unwrap_or(0);
    let season = if name.starts_with("Winter") {
        0
    } else if name.starts_with("Spring") {
        1
    } else if name.starts_with("Summer Session 1") || name.starts_with("Summer Session I ") {
        2
    } else if name.starts_with("Summer") {
        3
    } else if name.starts_with("Special") {
        4
    } else {
        5 // Fall
    };
    year * 10 + season
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TermRef {
    pub id: i32,
    pub name: String,
    pub order: i32,
}

impl Dataset {
    pub fn term_ref(&self, id: i32) -> TermRef {
        let name = self.terms.get(&id).cloned().unwrap_or_default();
        TermRef {
            id,
            order: term_order(&name),
            name,
        }
    }

    pub fn instructor_name(&self, id: i32) -> String {
        self.instructors.get(&id).cloned().unwrap_or_default()
    }

    pub fn unit_name(&self, id: i32) -> String {
        self.units.get(&id).cloned().unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// Aggregation

/// Raw, summed response counts for a set of sections plus a few derived
/// metrics. Clients can recompute anything from the raw arrays.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Aggregate {
    pub sections: usize,
    pub enrollment: i64,
    pub responses: i64,
    /// Deduplicated grades received [A, B, C, D, F, P, NP].
    pub actual_grades: [i64; 7],
    /// Grades students expected [A, B, C, D, F, P, NP].
    pub expected_grades: [i64; 7],
    /// Hours per week buckets (0-1 ... 20+), 2024+ form.
    pub hours: [i64; 11],
    /// Hours per week, 4-bucket 2023 form.
    pub legacy_hours: [i64; 4],
    /// [always, usually, sometimes, seldom, never]
    pub attendance: [i64; 5],
    /// 11 questions x [SA, A, N, D, SD, N/A]
    pub ratings: [[i64; 6]; 11],
    pub gpa: Option<f64>,
    pub expected_gpa: Option<f64>,
    pub avg_hours: Option<f64>,
    /// Mean of the 11 question means (1-5).
    pub rating: Option<f64>,
    /// Mean of the 5 instructor question means (1-5).
    pub instructor_rating: Option<f64>,
    pub first_term: Option<TermRef>,
    pub last_term: Option<TermRef>,
}

fn add<const N: usize>(acc: &mut [i64; N], v: &[i32]) {
    if v.len() == N {
        for (a, x) in acc.iter_mut().zip(v) {
            *a += *x as i64;
        }
    }
}

pub fn gpa(g: &[i64; 7]) -> Option<f64> {
    let den = g[0] + g[1] + g[2] + g[3] + g[4];
    (den > 0).then(|| (4 * g[0] + 3 * g[1] + 2 * g[2] + g[3]) as f64 / den as f64)
}

fn likert_mean(c: &[i64; 6]) -> Option<f64> {
    let n = c[0] + c[1] + c[2] + c[3] + c[4];
    (n > 0).then(|| (5 * c[0] + 4 * c[1] + 3 * c[2] + 2 * c[3] + c[4]) as f64 / n as f64)
}

fn mean(xs: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    let v: Vec<f64> = xs.flatten().collect();
    (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64)
}

impl Dataset {
    pub fn aggregate(&self, idxs: &[usize]) -> Aggregate {
        let mut a = Aggregate {
            sections: idxs.len(),
            enrollment: 0,
            responses: 0,
            actual_grades: [0; 7],
            expected_grades: [0; 7],
            hours: [0; 11],
            legacy_hours: [0; 4],
            attendance: [0; 5],
            ratings: [[0; 6]; 11],
            gpa: None,
            expected_gpa: None,
            avg_hours: None,
            rating: None,
            instructor_rating: None,
            first_term: None,
            last_term: None,
        };
        let mut seen_groups = HashSet::new();
        let mut first: Option<(i32, i32)> = None;
        let mut last: Option<(i32, i32)> = None;

        for &i in idxs {
            let s = &self.sections[i];
            a.enrollment += s.enrollment as i64;
            a.responses += s.responses as i64;
            if seen_groups.insert(s.grade_group) {
                add(&mut a.actual_grades, &s.actual_grades);
            }
            add(&mut a.expected_grades, &s.expected_grades);
            add(&mut a.hours, &s.hours);
            add(&mut a.legacy_hours, &s.hours);
            add(&mut a.attendance, &s.attendance);
            for (q, counts) in s.ratings.iter().enumerate() {
                add(&mut a.ratings[q], counts);
            }
            let order = term_order(self.terms.get(&s.term_id).map(String::as_str).unwrap_or(""));
            if first.is_none_or(|(o, _)| order < o) {
                first = Some((order, s.term_id));
            }
            if last.is_none_or(|(o, _)| order > o) {
                last = Some((order, s.term_id));
            }
        }

        a.gpa = gpa(&a.actual_grades);
        a.expected_gpa = gpa(&a.expected_grades);
        let (mut hn, mut hs) = (0i64, 0f64);
        for (n, w) in a.hours.iter().zip(HOURS_WEIGHTS) {
            hn += n;
            hs += *n as f64 * w;
        }
        for (n, w) in a.legacy_hours.iter().zip(LEGACY_HOURS_WEIGHTS) {
            hn += n;
            hs += *n as f64 * w;
        }
        a.avg_hours = (hn > 0).then(|| hs / hn as f64);
        a.rating = mean(a.ratings.iter().map(likert_mean));
        a.instructor_rating = mean(a.ratings[6..].iter().map(likert_mean));
        a.first_term = first.map(|(_, id)| self.term_ref(id));
        a.last_term = last.map(|(_, id)| self.term_ref(id));
        a
    }
}

// ---------------------------------------------------------------------------
// Search helpers

/// Lowercase alphanumerics only, e.g. "CSE|101" -> "cse101".
pub fn compact(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Every whitespace-separated token of `query` appears somewhere in `text`.
pub fn tokens_match(text: &str, query: &str) -> bool {
    let text = text.to_lowercase();
    query
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
        .all(|t| text.contains(&t.to_lowercase()))
}
