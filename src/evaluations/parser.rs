use crate::common;
use crate::database::Course;
use crate::evaluations::{get_or_create_instructor_id, get_or_create_term_id};
use anyhow::{anyhow, Result};
use indicatif::ProgressBar;
use regex::Regex;
use reqwest::Client;
use scraper::{Html, Selector};
use sqlx::{Pool, Postgres};
use tokio::time::Instant;

/// Fetches and saves the evaluations for `sids` in parallel across all sessions.
/// Returns how many rows were inserted or changed, and which sections failed.
pub async fn save_evals(
    conn: &Pool<Postgres>,
    sids: Vec<(i32, &Course)>,
    pb: &ProgressBar,
) -> Result<(u64, Vec<(i32, anyhow::Error)>)> {
    pb.set_length(sids.len() as u64);

    let (saved, failures) = common::run_parallel(sids, pb, |client, (sid, course)| async move {
        let start = Instant::now();
        let eval = get_eval(&client, sid, course).await?;
        let saved = upsert_eval(conn, eval).await?;
        pb.println(format!(
            "Parsed section {} ({}) in {:?}",
            sid,
            course.code,
            start.elapsed()
        ));
        Ok(saved)
    })
    .await?;

    let failures = failures
        .into_iter()
        .map(|((sid, _), e)| (sid, e))
        .collect::<Vec<_>>();
    for (sid, e) in &failures {
        eprintln!("[-] section {sid} failed: {e:#}");
    }

    Ok((saved.iter().sum(), failures))
}

/// Inserts the evaluation, or updates the stored one if anything differs.
/// Returns 1 if a row was inserted or changed, 0 if it was already up to date.
async fn upsert_eval(conn: &Pool<Postgres>, eval: Evaluation) -> Result<u64> {
    let term_id = get_or_create_term_id(conn, eval.term).await?;
    let instructor_id = get_or_create_instructor_id(conn, eval.instructor).await?;
    Ok(sqlx::query(
        "
        INSERT INTO evaluations (
            sid, section_name, course_code, term_id, instructor_id,
            enrollment, responses,
            class_helped_understanding, assignments_helped_understanding, fair_exams,
            timely_feedback, developed_understanding, engaging, communication,
            help_opportunities, effective_methods, timeliness, welcoming, materials,
            hours, expected_grades, actual_grades
        )
        VALUES (
            $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11,
            $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22
        )
        ON CONFLICT (sid) DO UPDATE SET
            section_name = EXCLUDED.section_name, course_code = EXCLUDED.course_code,
            term_id = EXCLUDED.term_id, instructor_id = EXCLUDED.instructor_id,
            enrollment = EXCLUDED.enrollment, responses = EXCLUDED.responses,
            class_helped_understanding = EXCLUDED.class_helped_understanding,
            assignments_helped_understanding = EXCLUDED.assignments_helped_understanding,
            fair_exams = EXCLUDED.fair_exams, timely_feedback = EXCLUDED.timely_feedback,
            developed_understanding = EXCLUDED.developed_understanding,
            engaging = EXCLUDED.engaging, communication = EXCLUDED.communication,
            help_opportunities = EXCLUDED.help_opportunities,
            effective_methods = EXCLUDED.effective_methods, timeliness = EXCLUDED.timeliness,
            welcoming = EXCLUDED.welcoming, materials = EXCLUDED.materials,
            hours = EXCLUDED.hours, expected_grades = EXCLUDED.expected_grades,
            actual_grades = EXCLUDED.actual_grades
        WHERE (evaluations.section_name, evaluations.course_code, evaluations.term_id,
               evaluations.instructor_id, evaluations.enrollment, evaluations.responses,
               evaluations.class_helped_understanding, evaluations.assignments_helped_understanding,
               evaluations.fair_exams, evaluations.timely_feedback,
               evaluations.developed_understanding, evaluations.engaging,
               evaluations.communication, evaluations.help_opportunities,
               evaluations.effective_methods, evaluations.timeliness, evaluations.welcoming,
               evaluations.materials, evaluations.hours, evaluations.expected_grades,
               evaluations.actual_grades)
          IS DISTINCT FROM
              (EXCLUDED.section_name, EXCLUDED.course_code, EXCLUDED.term_id,
               EXCLUDED.instructor_id, EXCLUDED.enrollment, EXCLUDED.responses,
               EXCLUDED.class_helped_understanding, EXCLUDED.assignments_helped_understanding,
               EXCLUDED.fair_exams, EXCLUDED.timely_feedback,
               EXCLUDED.developed_understanding, EXCLUDED.engaging,
               EXCLUDED.communication, EXCLUDED.help_opportunities,
               EXCLUDED.effective_methods, EXCLUDED.timeliness, EXCLUDED.welcoming,
               EXCLUDED.materials, EXCLUDED.hours, EXCLUDED.expected_grades,
               EXCLUDED.actual_grades)
        ",
    )
    .bind(eval.sid)
    .bind(eval.section_name)
    .bind(eval.course_code)
    .bind(term_id)
    .bind(instructor_id)
    .bind(eval.enrollment)
    .bind(eval.responses)
    .bind(eval.class_helped_understanding)
    .bind(eval.assignments_helped_understanding)
    .bind(eval.fair_exams)
    .bind(eval.timely_feedback)
    .bind(eval.developed_understanding)
    .bind(eval.engaging)
    .bind(eval.communication)
    .bind(eval.help_opportunities)
    .bind(eval.effective_methods)
    .bind(eval.timeliness)
    .bind(eval.welcoming)
    .bind(eval.materials)
    .bind(eval.hours)
    .bind(eval.expected_grades)
    .bind(eval.actual_grades)
    .execute(conn)
    .await?
    .rows_affected())
}

async fn get_eval(client: &Client, sid: i32, course: &Course) -> Result<Evaluation> {
    let html = get_eval_html(client, sid).await?;
    let eval = parse(&html, sid, course)?;

    Ok(eval)
}

async fn get_eval_html(client: &Client, sid: i32) -> Result<Html> {
    let url = format!(
        "https://academicaffairs.ucsd.edu/Modules/Evals/SET/Reports/SETSummary.aspx?sid={sid}"
    );
    let res = common::send(client.get(url)).await?;
    let text = res.text().await?;

    Ok(Html::parse_document(&text))
}

#[derive(Debug)]
struct Evaluation {
    sid: i32,
    section_name: String,
    course_code: String,
    term: String,
    instructor: String,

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
}

fn parse(html: &Html, sid: i32, course: &Course) -> Result<Evaluation> {
    let (instructor, (term, section_name)) = {
        let selector =
            Selector::parse("#ContentPlaceHolder1_EvalsContentPlaceHolder_lblSummaryTitle > p")
                .unwrap();
        let mut title = html.select(&selector);
        let mut iter = title
            .next()
            .ok_or(anyhow!("Could not find title"))?
            .children()
            .filter_map(|child| child.value().as_text());
        (
            iter.next()
                .map(|s| s.rmatch_indices(',').nth(1).map(|(i, _)| s.split_at(i + 2)))
                .unwrap_or(None)
                .ok_or(anyhow!("Could not find instructor name"))?
                .1
                .trim(),
            {
                let (first, second) = iter
                    .next()
                    .map(|s| s.split_once(","))
                    .unwrap_or(None)
                    .ok_or(anyhow!("Could not parse term"))?;
                (
                    first.trim(),
                    Regex::new(r"Section ID .*? \((.*?)\)")?
                        .captures(second)
                        .map(|captures| captures.get(1))
                        .unwrap_or(None)
                        .map(|m| m.as_str())
                        .ok_or(anyhow!("No matches for section ID"))?,
                )
            },
        )
    };

    let (responses, enrollment) = {
        let selector = Selector::parse(
            "#ContentPlaceHolder1_EvalsContentPlaceHolder_lblSummaryTitle > p:nth-child(2)",
        )
        .unwrap();
        let mut stats = html
            .select(&selector)
            .next()
            .ok_or(anyhow!("Could not find stats"))?
            .children()
            .filter_map(|child| {
                child
                    .value()
                    .as_text()
                    .map(|text| text.split_once(": "))
                    .unwrap_or(None)
                    .map(|(_, s)| s.trim().parse::<i32>().ok())
                    .unwrap_or(None)
            });
        (
            stats
                .next()
                .ok_or(anyhow!("Could not find response count"))?,
            stats
                .next()
                .ok_or(anyhow!("Could not find enrollment count"))?,
        )
    };

    let expected_grades = parse_grades_table(
        html,
        Selector::parse(
            "#ContentPlaceHolder1_EvalsContentPlaceHolder_tblExpectedGrades > tbody > tr",
        )
        .unwrap(),
    )
    .unwrap_or_default();

    let actual_grades = parse_grades_table(
        html,
        Selector::parse(
            "#ContentPlaceHolder1_EvalsContentPlaceHolder_tblGradesReceived > tbody > tr",
        )
        .unwrap(),
    )?;

    let questions = Questionnaire::parse(html)?;
    let scale = |prefixes: &[&str]| questions.answers(prefixes, &[6]);

    Ok(Evaluation {
        sid,
        section_name: section_name.to_string(),
        course_code: course.code.clone(),
        term: term.to_string(),
        instructor: instructor.to_string(),
        enrollment,
        responses,
        class_helped_understanding: scale(&["class sessions"])?,
        assignments_helped_understanding: scale(&["assignments"])?,
        fair_exams: scale(&["exams and other assessments"])?,
        timely_feedback: scale(&["i received timely and helpful feedback"])?,
        developed_understanding: scale(&[
            "the course developed",
            // MGT form: "...helped me develop my own critical perspectives"
            "the course helped me develop",
        ])?,
        engaging: scale(&["the course was intellectually stimulating"])?,
        communication: scale(&["the instructor effectively communicated"])?,
        help_opportunities: scale(&[
            "there were sufficient opportunities",
            // MGT form: "There were opportunities offered for me to get help"
            "there were opportunities",
        ])?,
        effective_methods: scale(&["the instructor incorporated teaching methods"])?,
        timeliness: scale(&["the instructor arrived on time"])?,
        welcoming: scale(&["the instructor created a welcoming"])?,
        materials: questions.answers(&["how often did you attend"], &[5])?,
        // 11 buckets on current forms, 4 on the Fall 2023 form
        hours: questions.answers(&["hours per week"], &[11, 4])?,
        expected_grades,
        actual_grades,
    })
}

fn parse_grades_table(html: &Html, selector: Selector) -> Result<Vec<i32>> {
    let td_selector = Selector::parse("td").unwrap();

    html.select(&selector)
        .next()
        .ok_or(anyhow!("Could not find expected grades table"))?
        .select(&td_selector)
        .map(|col| {
            col.text()
                .collect::<String>()
                .trim()
                .parse::<i32>()
                .map_err(|err| anyhow!(err))
        })
        .collect::<Result<Vec<i32>>>()
}

/// The questionnaire section, keyed by question text. Forms differ between
/// terms and course types (e.g. online courses add questions and reorder the
/// standard ones), so questions are looked up by text rather than position.
struct Questionnaire {
    /// (lowercased question text, answer counts per choice)
    questions: Vec<(String, Vec<i32>)>,
}

impl Questionnaire {
    fn parse(html: &Html) -> Result<Self> {
        let mut questions = Vec::new();
        for index in 0.. {
            let selector = Selector::parse(&format!(
                "#ContentPlaceHolder1_EvalsContentPlaceHolder_rptQuestionnaire_lblQuestionText_{index}"
            ))
            .map_err(|e| anyhow!("{e:?}"))?;
            let Some(text) = html.select(&selector).next() else {
                break;
            };
            let text = text.text().collect::<String>().trim().to_lowercase();
            questions.push((text, parse_choices(html, index)?));
        }
        if questions.is_empty() {
            return Err(anyhow!("No questionnaire found"));
        }
        Ok(Self { questions })
    }

    /// Answer counts for the first question starting with one of `prefixes`
    /// (different forms word some questions differently), which must have one
    /// of the `sizes` numbers of choices.
    fn answers(&self, prefixes: &[&str], sizes: &[usize]) -> Result<Vec<i32>> {
        let (text, counts) = prefixes
            .iter()
            .find_map(|prefix| self.questions.iter().find(|(text, _)| text.starts_with(prefix)))
            .ok_or_else(|| anyhow!("No question starting with {prefixes:?}"))?;
        if !sizes.contains(&counts.len()) {
            return Err(anyhow!(
                "Question {text:?} has {} choices, expected one of {sizes:?}",
                counts.len()
            ));
        }
        Ok(counts.clone())
    }
}

fn parse_choices(html: &Html, index: usize) -> Result<Vec<i32>> {
    let mut result = Vec::new();
    for i in 0.. {
        let selector = Selector::parse(&format!("#ContentPlaceHolder1_EvalsContentPlaceHolder_rptQuestionnaire_rptChoices_{index}_rbSelect_{i}"))
            .map_err(|e| anyhow!("{e:?}"))?;
        let Some(choice) = html.select(&selector).next() else {
            break;
        };
        let text: String = choice.text().take(1).collect();
        result.push(text.trim().parse::<i32>()?);
    }
    Ok(result)
}
