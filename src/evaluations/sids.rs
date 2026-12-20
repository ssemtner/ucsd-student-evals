use crate::common;
use crate::database::{Course, SectionId};
use anyhow::{anyhow, Result};
use regex::Regex;
use reqwest::Client;
use sqlx::{query, query_as, Pool, Postgres};
use tokio::time::Instant;

pub async fn save_all_sids(conn: &Pool<Postgres>) -> Result<()> {
    let courses = query_as!(Course, "SELECT code, name, unit_id FROM courses")
        .fetch_all(conn)
        .await?;

    let pb = common::progress_bar(courses.len() as u64);
    let (results, errors) = common::run_parallel(courses.iter().collect(), &pb, |client, course: &Course| {
        let pb = &pb;
        async move {
            let start = Instant::now();
            let sids = get_sids(&client, course).await?;
            pb.println(format!(
                "[+] found {} SIDs for {} in {:?}",
                sids.len(),
                course.name,
                start.elapsed()
            ));
            Ok(sids.into_iter().map(move |sid| (course, sid)).collect::<Vec<_>>())
        }
    })
    .await?;
    pb.finish();

    let sids = results.into_iter().flatten().collect::<Vec<_>>();
    println!("Found {} SIDs with {} errors", sids.len(), errors.len());
    for (course, e) in &errors {
        println!("[-] {}: {e:#}", course.code);
    }

    let values = sids
        .clone()
        .into_iter()
        .map(|(course, sid)| SectionId {
            sid,
            course_code: course.code.clone(),
        })
        .collect::<Vec<_>>();

    let saved = query!(
        "
            INSERT INTO sids (sid, course_code)
            SELECT * FROM UNNEST($1::int[], $2::text[])
            ON CONFLICT DO NOTHING
        ",
        &values.iter().map(|s| s.sid).collect::<Vec<_>>()[..],
        &values
            .into_iter()
            .map(|s| s.course_code)
            .collect::<Vec<_>>()[..]
    )
    .execute(conn)
    .await?
    .rows_affected();

    println!("{saved} SIDs saved");

    Ok(())
}

async fn get_sids(client: &Client, course: &Course) -> Result<Vec<i32>> {
    let res = client
        .post("https://academicaffairs.ucsd.edu/Modules/Evals/SET/Reports/Search.aspx")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .form(&[
            ("__EVENTTARGET", "".to_string()),
            ("ctl00$ctl00$ContentPlaceHolder1$EvalsContentPlaceHolder$ddlUnit", course.unit_id.to_string()),
            (
                "ctl00$ctl00$ContentPlaceHolder1$EvalsContentPlaceHolder$CascadingDropDown4_ClientState",
                format!("{}:::{}", course.code, course.name.replace(" ", "+"))
            ),
            ("ctl00$ctl00$ContentPlaceHolder1$EvalsContentPlaceHolder$btnSubmit", "Search".to_string())
        ]);
    let text = common::send(res).await?.text().await?;

    let re = Regex::new(r#"window\.open\('SETSummary\.aspx\?sid=([0-9]*?)',"#)?;
    let res = re
        .captures_iter(&text)
        .map(|c| {
            c.get(1)
                .ok_or(anyhow!("Match had no groups"))
                .map(|m| m.as_str().parse::<i32>().unwrap())
        })
        .collect::<Result<Vec<_>>>();

    res
}
