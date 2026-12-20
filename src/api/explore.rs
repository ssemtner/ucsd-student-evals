//! Rich, read-only endpoints served from the in-memory [`Dataset`].
//!
//! - `GET /v1/stats`                 site-wide totals, terms, overall aggregate
//! - `GET /v1/search?q=&limit=`      courses, instructors and departments
//! - `GET /v1/course-stats`          compact aggregates for every course
//! - `GET /v1/courses/:code`         a course with every section's raw data
//! - `GET /v1/instructors?q=&page=`  instructor list
//! - `GET /v1/instructors/:id`       an instructor with every section's raw data
//! - `GET /v1/units`                 departments with aggregates
//! - `GET /v1/units/:id`             a department's courses and instructors

use super::data::{compact, dataset, tokens_match, Aggregate, Dataset, TermRef};
use crate::api::internal_error;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};
use sqlx::{Pool, Postgres};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

type ApiResult<T> = Result<Json<T>, (StatusCode, String)>;

async fn ds(pool: &Pool<Postgres>) -> Result<Arc<Dataset>, (StatusCode, String)> {
    dataset(pool).await.map_err(internal_error)
}

fn not_found(what: &str) -> (StatusCode, String) {
    (StatusCode::NOT_FOUND, format!("{what} not found"))
}

#[derive(Serialize)]
struct Ref<T: Serialize> {
    id: T,
    name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CourseRef {
    code: String,
    name: String,
    unit: Ref<i32>,
}

impl Dataset {
    fn course_ref(&self, code: &str) -> CourseRef {
        let c = self.courses.get(code);
        let unit_id = c.map(|c| c.unit_id).unwrap_or_default();
        CourseRef {
            code: code.to_string(),
            name: c.map(|c| c.name.clone()).unwrap_or_default(),
            unit: Ref {
                id: unit_id,
                name: self.unit_name(unit_id),
            },
        }
    }

    fn section_out(&self, i: usize) -> SectionOut {
        let s = &self.sections[i];
        let group = &self.grade_groups[s.grade_group];
        SectionOut {
            sid: s.sid,
            section: s.section.clone(),
            course: self.course_ref(&s.course_code),
            term: self.term_ref(s.term_id),
            instructor: Ref {
                id: s.instructor_id,
                name: self.instructor_name(s.instructor_id),
            },
            enrollment: s.enrollment,
            responses: s.responses,
            ratings: s.ratings.clone(),
            attendance: s.attendance.clone(),
            hours: s.hours.clone(),
            expected_grades: s.expected_grades.clone(),
            actual_grades: s.actual_grades.clone(),
            grade_group: s.grade_group,
            grade_group_sections: group.sections.len(),
            grade_group_instructors: group.instructors.len(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SectionOut {
    sid: i32,
    section: String,
    course: CourseRef,
    term: TermRef,
    instructor: Ref<i32>,
    enrollment: i32,
    responses: i32,
    ratings: Vec<Vec<i32>>,
    attendance: Vec<i32>,
    hours: Vec<i32>,
    expected_grades: Vec<i32>,
    actual_grades: Vec<i32>,
    /// Sections sharing an identical grades-received report have the same id.
    grade_group: usize,
    grade_group_sections: usize,
    grade_group_instructors: usize,
}

// ---------------------------------------------------------------------------
// /v1/stats

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Stats {
    courses: usize,
    instructors: usize,
    units: usize,
    terms: Vec<TermStat>,
    summary: Aggregate,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TermStat {
    #[serde(flatten)]
    term: TermRef,
    sections: usize,
}

pub async fn stats(State(pool): State<Pool<Postgres>>) -> ApiResult<Stats> {
    let ds = ds(&pool).await?;
    let mut per_term: HashMap<i32, usize> = HashMap::new();
    for s in &ds.sections {
        *per_term.entry(s.term_id).or_default() += 1;
    }
    let mut terms: Vec<TermStat> = per_term
        .into_iter()
        .map(|(id, sections)| TermStat {
            term: ds.term_ref(id),
            sections,
        })
        .collect();
    terms.sort_by_key(|t| t.term.order);
    let all: Vec<usize> = (0..ds.sections.len()).collect();
    Ok(Json(Stats {
        courses: ds.courses.values().filter(|c| !c.sections.is_empty()).count(),
        instructors: ds.by_instructor.len(),
        units: ds.by_unit.len(),
        terms,
        summary: ds.aggregate(&all),
    }))
}

// ---------------------------------------------------------------------------
// /v1/search

#[derive(Deserialize)]
pub struct SearchQuery {
    q: Option<String>,
    limit: Option<usize>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CourseSummary {
    code: String,
    name: String,
    unit: Ref<i32>,
    instructors: usize,
    summary: Aggregate,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InstructorSummary {
    id: i32,
    name: String,
    courses: usize,
    summary: Aggregate,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UnitRef {
    id: i32,
    name: String,
    courses: usize,
    sections: usize,
}

#[derive(Serialize)]
pub struct SearchResults {
    courses: Vec<CourseSummary>,
    instructors: Vec<InstructorSummary>,
    units: Vec<UnitRef>,
}

impl Dataset {
    fn course_summary(&self, code: &str, idxs: &[usize]) -> CourseSummary {
        let r = self.course_ref(code);
        let mut instructors: Vec<i32> = idxs.iter().map(|&i| self.sections[i].instructor_id).collect();
        instructors.sort_unstable();
        instructors.dedup();
        CourseSummary {
            code: r.code,
            name: r.name,
            unit: r.unit,
            instructors: instructors.len(),
            summary: self.aggregate(idxs),
        }
    }

    fn instructor_summary(&self, id: i32, idxs: &[usize]) -> InstructorSummary {
        let mut courses: Vec<&str> = idxs.iter().map(|&i| self.sections[i].course_code.as_str()).collect();
        courses.sort_unstable();
        courses.dedup();
        InstructorSummary {
            id,
            name: self.instructor_name(id),
            courses: courses.len(),
            summary: self.aggregate(idxs),
        }
    }

    fn unit_ref(&self, id: i32) -> UnitRef {
        let idxs = self.by_unit.get(&id).map(Vec::as_slice).unwrap_or(&[]);
        UnitRef {
            id,
            name: self.unit_name(id),
            courses: self
                .courses
                .values()
                .filter(|c| c.unit_id == id && !c.sections.is_empty())
                .count(),
            sections: idxs.len(),
        }
    }
}

pub async fn search(
    State(pool): State<Pool<Postgres>>,
    Query(args): Query<SearchQuery>,
) -> ApiResult<SearchResults> {
    let ds = ds(&pool).await?;
    let q = args.q.unwrap_or_default();
    let q = q.trim();
    let limit = args.limit.unwrap_or(8).clamp(1, 50);
    let cq = compact(q);

    // Courses: code match ("cse101", "CSE 101", "cse 1") ranks above name match.
    let mut courses: Vec<(u8, usize, &str)> = ds
        .courses
        .values()
        .filter(|c| !c.sections.is_empty())
        .filter_map(|c| {
            let code = compact(&c.code);
            let rank = if cq.is_empty() {
                2
            } else if code == cq {
                0
            } else if code.starts_with(&cq) {
                1
            } else if tokens_match(&c.name, q) {
                2
            } else {
                return None;
            };
            Some((rank, c.sections.len(), c.code.as_str()))
        })
        .collect();
    courses.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(a.2.cmp(b.2)));
    let courses = courses
        .into_iter()
        .take(limit)
        .map(|(_, _, code)| ds.course_summary(code, &ds.courses[code].sections))
        .collect();

    let mut instructors: Vec<(usize, i32)> = if q.len() < 2 {
        Vec::new()
    } else {
        ds.by_instructor
            .iter()
            .filter(|(id, _)| tokens_match(&ds.instructor_name(**id), q))
            .map(|(id, s)| (s.len(), *id))
            .collect()
    };
    instructors.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let instructors = instructors
        .into_iter()
        .take(limit)
        .map(|(_, id)| ds.instructor_summary(id, &ds.by_instructor[&id]))
        .collect();

    let mut units: Vec<UnitRef> = if q.len() < 2 {
        Vec::new()
    } else {
        ds.by_unit
            .keys()
            .filter(|id| tokens_match(&ds.unit_name(**id), q))
            .map(|id| ds.unit_ref(*id))
            .collect()
    };
    units.sort_by(|a, b| b.sections.cmp(&a.sections));
    units.truncate(limit.min(5));

    Ok(Json(SearchResults {
        courses,
        instructors,
        units,
    }))
}

// ---------------------------------------------------------------------------
// /v1/courses/:code

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CourseDetail {
    code: String,
    name: String,
    unit: Ref<i32>,
    summary: Aggregate,
    sections: Vec<SectionOut>,
}

/// Accepts "CSE|101", "cse 101", "CSE-101", "cse101" style codes.
fn resolve_course<'a>(ds: &'a Dataset, raw: &str) -> Option<&'a str> {
    let normalized = raw.trim().to_uppercase().replace([' ', '-', '+'], "|");
    if let Some(c) = ds.courses.get(&normalized) {
        return Some(&c.code);
    }
    let target = compact(raw);
    ds.courses
        .values()
        .find(|c| compact(&c.code) == target)
        .map(|c| c.code.as_str())
}

pub async fn course(
    State(pool): State<Pool<Postgres>>,
    Path(code): Path<String>,
) -> ApiResult<CourseDetail> {
    let ds = ds(&pool).await?;
    let code = resolve_course(&ds, &code).ok_or_else(|| not_found("Course"))?;
    let course = &ds.courses[code];
    let r = ds.course_ref(code);
    Ok(Json(CourseDetail {
        code: r.code,
        name: r.name,
        unit: r.unit,
        summary: ds.aggregate(&course.sections),
        sections: course.sections.iter().map(|&i| ds.section_out(i)).collect(),
    }))
}

// ---------------------------------------------------------------------------
// /v1/instructors

#[derive(Deserialize)]
pub struct ListQuery {
    q: Option<String>,
    page: Option<usize>,
    per_page: Option<usize>,
}

pub async fn instructors(
    State(pool): State<Pool<Postgres>>,
    Query(args): Query<ListQuery>,
) -> ApiResult<Vec<InstructorSummaryOut>> {
    let ds = ds(&pool).await?;
    let q = args.q.unwrap_or_default();
    let per_page = args.per_page.unwrap_or(20).clamp(1, 100);
    let page = args.page.unwrap_or(1).max(1);
    let mut ids: Vec<(usize, i32)> = ds
        .by_instructor
        .iter()
        .filter(|(id, _)| tokens_match(&ds.instructor_name(**id), &q))
        .map(|(id, s)| (s.len(), *id))
        .collect();
    ids.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    Ok(Json(
        ids.into_iter()
            .skip((page - 1) * per_page)
            .take(per_page)
            .map(|(_, id)| InstructorSummaryOut(ds.instructor_summary(id, &ds.by_instructor[&id])))
            .collect(),
    ))
}

#[derive(Serialize)]
#[serde(transparent)]
pub struct InstructorSummaryOut(InstructorSummary);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructorDetail {
    id: i32,
    name: String,
    summary: Aggregate,
    sections: Vec<SectionOut>,
}

pub async fn instructor(
    State(pool): State<Pool<Postgres>>,
    Path(id): Path<i32>,
) -> ApiResult<InstructorDetail> {
    let ds = ds(&pool).await?;
    let idxs = ds.by_instructor.get(&id).ok_or_else(|| not_found("Instructor"))?;
    Ok(Json(InstructorDetail {
        id,
        name: ds.instructor_name(id),
        summary: ds.aggregate(idxs),
        sections: idxs.iter().map(|&i| ds.section_out(i)).collect(),
    }))
}

// ---------------------------------------------------------------------------
// /v1/units

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnitSummary {
    id: i32,
    name: String,
    courses: usize,
    instructors: usize,
    summary: Aggregate,
}

pub async fn units(State(pool): State<Pool<Postgres>>) -> ApiResult<Vec<UnitSummary>> {
    let ds = ds(&pool).await?;
    let mut out: Vec<UnitSummary> = ds
        .by_unit
        .iter()
        .map(|(id, idxs)| {
            let mut ins: Vec<i32> = idxs.iter().map(|&i| ds.sections[i].instructor_id).collect();
            ins.sort_unstable();
            ins.dedup();
            UnitSummary {
                id: *id,
                name: ds.unit_name(*id),
                courses: ds.unit_ref(*id).courses,
                instructors: ins.len(),
                summary: ds.aggregate(idxs),
            }
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Json(out))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnitDetail {
    id: i32,
    name: String,
    summary: Aggregate,
    courses: Vec<CourseSummary>,
    instructors: Vec<InstructorSummary>,
}

pub async fn unit(
    State(pool): State<Pool<Postgres>>,
    Path(id): Path<i32>,
) -> ApiResult<UnitDetail> {
    let ds = ds(&pool).await?;
    let idxs = ds.by_unit.get(&id).ok_or_else(|| not_found("Department"))?;

    let mut by_course: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    let mut by_instructor: HashMap<i32, Vec<usize>> = HashMap::new();
    for &i in idxs {
        let s = &ds.sections[i];
        by_course.entry(s.course_code.as_str()).or_default().push(i);
        by_instructor.entry(s.instructor_id).or_default().push(i);
    }
    let courses = by_course
        .into_iter()
        .map(|(code, idxs)| ds.course_summary(code, &idxs))
        .collect();
    let mut instructors: Vec<InstructorSummary> = by_instructor
        .into_iter()
        .map(|(id, idxs)| ds.instructor_summary(id, &idxs))
        .collect();
    instructors.sort_by(|a, b| b.summary.sections.cmp(&a.summary.sections).then(a.name.cmp(&b.name)));

    Ok(Json(UnitDetail {
        id,
        name: ds.unit_name(id),
        summary: ds.aggregate(idxs),
        courses,
        instructors,
    }))
}

// ---------------------------------------------------------------------------
// /v1/course-stats

/// Compact per-course aggregates for every evaluated course, used to rank a
/// course's difficulty and workload against the whole campus.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CourseStat {
    code: String,
    unit_id: i32,
    sections: usize,
    enrollment: i64,
    gpa: Option<f64>,
    avg_hours: Option<f64>,
    rating: Option<f64>,
}

pub async fn course_stats(State(pool): State<Pool<Postgres>>) -> ApiResult<Vec<CourseStat>> {
    let ds = ds(&pool).await?;
    let mut out: Vec<CourseStat> = ds
        .courses
        .values()
        .filter(|c| !c.sections.is_empty())
        .map(|c| {
            let a = ds.aggregate(&c.sections);
            CourseStat {
                code: c.code.clone(),
                unit_id: c.unit_id,
                sections: a.sections,
                enrollment: a.enrollment,
                gpa: a.gpa.map(|g| (g * 1000.0).round() / 1000.0),
                avg_hours: a.avg_hours.map(|h| (h * 100.0).round() / 100.0),
                rating: a.rating.map(|r| (r * 1000.0).round() / 1000.0),
            }
        })
        .collect();
    out.sort_by(|a, b| a.code.cmp(&b.code));
    Ok(Json(out))
}
