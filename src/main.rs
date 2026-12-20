mod api;
mod common;
mod cookies;
mod courses;
mod database;
mod evaluations;

use crate::common::progress_bar;
use std::collections::HashMap;
use crate::courses::get_all_courses;
use crate::database::establish_connection;
use crate::evaluations::save_evals;
use crate::evaluations::sids::save_all_sids;
use anyhow::Result;
use clap::{Parser, Subcommand};
use config::Config;
use courses::display_stats;
use database::Course;
use serde::Deserialize;
use sqlx::{query, query_as};
use tokio::sync::OnceCell;

static SETTINGS: OnceCell<Settings> = OnceCell::const_new();

pub(crate) fn settings() -> &'static Settings {
    SETTINGS.get().unwrap()
}

#[derive(Deserialize, Debug)]
struct Settings {
    service_url: String,
    proxy_username: Option<String>,
    proxy_password: Option<String>,
    cookies_token: String,
    database_url: String,
    /// Parallel sessions to request from the cookie provider (one in-flight request each)
    #[serde(default = "default_sessions")]
    sessions: usize,
}

fn default_sessions() -> usize {
    24
}

#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    Courses {
        #[command(subcommand)]
        command: CourseCommands,
    },
    Evals {
        #[command(subcommand)]
        command: EvalCommands,
    },
    Reauth,
    Serve {
        host: Option<String>,
    },
}

#[derive(Subcommand)]
enum CourseCommands {
    Stats,
    Fetch,
}

#[derive(Subcommand)]
enum EvalCommands {
    Stats,
    Fetch {
        course: Option<String>,
        /// Re-fetch sections that already have an evaluation and update changed rows
        #[arg(long)]
        all: bool,
    },
    Sids,
}

#[tokio::main]
async fn main() -> Result<()> {
    {
        let settings = Config::builder()
            .add_source(config::Environment::default().separator(""))
            .add_source(config::File::with_name("config.toml").required(false))
            .build()?;
        SETTINGS.set(settings.try_deserialize::<Settings>()?)?;
    }

    let conn = establish_connection().await?;

    let cli = Cli::parse();

    match cli.command {
        Commands::Reauth => {
            cookies::reauth().await?;
        }
        Commands::Courses {
            command: CourseCommands::Fetch,
        } => {
            get_all_courses(&conn).await?;
        }
        Commands::Courses {
            command: CourseCommands::Stats,
        } => {
            display_stats(&conn).await?;
        }
        Commands::Evals {
            command: EvalCommands::Sids,
        } => {
            save_all_sids(&conn).await?;
        }
        Commands::Evals {
            command: EvalCommands::Fetch { course, all },
        } => {
            let courses = query_as!(Course, "SELECT code, name, unit_id FROM courses")
                .fetch_all(&conn)
                .await?
                .into_iter()
                .map(|c| (c.code.clone(), c))
                .collect::<HashMap<_, _>>();
            let missing = sqlx::query_as::<_, (i32, String)>(
                "SELECT sid, course_code FROM sids
                 WHERE ($2 OR sid NOT IN (SELECT sid FROM evaluations))
                   AND ($1::text IS NULL OR course_code = $1)
                 ORDER BY course_code, sid",
            )
            .bind(&course)
            .bind(all)
            .fetch_all(&conn)
            .await?;
            let sids = missing
                .into_iter()
                .filter_map(|(sid, code)| courses.get(&code).map(|c| (sid, c)))
                .collect::<Vec<_>>();
            println!(
                "Fetching {} sections across {} sessions",
                sids.len(),
                common::clients()?.len()
            );

            let pb = progress_bar(sids.len() as u64);
            let (saved, failures) = save_evals(&conn, sids, &pb).await?;
            pb.finish();
            println!(
                "{} evaluations inserted or changed, {} failed",
                saved,
                failures.len()
            );
        }
        Commands::Evals {
            command: EvalCommands::Stats,
        } => {
            let evals = query!("SELECT COUNT(*) FROM evaluations")
                .fetch_one(&conn)
                .await?
                .count
                .unwrap_or(0);

            let sections =
                query!("SELECT COUNT(*) FROM sids WHERE sid NOT IN (SELECT sid FROM evaluations)")
                    .fetch_one(&conn)
                    .await?
                    .count
                    .unwrap_or(0);

            println!("{} evals", evals);
            println!("{} sections with no eval", sections);
        }
        Commands::Serve { host } => {
            let app = api::app(conn)?;
            let host = host.unwrap_or("0.0.0.0:3000".to_string());
            let listener = tokio::net::TcpListener::bind(&host).await?;
            axum::serve(listener, app.into_make_service()).await?;
        }
    }

    Ok(())
}
