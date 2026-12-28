//! When the weekly goals overview is written: the timer supervisor reads the
//! owner's one setting, `<ORKESTR_V2_HOME>/weekly-overview.json`, twice a
//! minute, so an edit counts without a restart. No file, no overview.
use orkestr_v2_store_sqlite::{ledger::WeeklyOverview, Store};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const CHECK: Duration = Duration::from_secs(30);

pub(crate) struct WeeklyOverviewCheck {
    path: PathBuf,
    list_link: String,
    checked: Option<Instant>,
    /// Last logged refusal, so a lasting one is logged once.
    refusal: Option<String>,
}

impl WeeklyOverviewCheck {
    pub(crate) fn at(home: &Path, origin: &str) -> Self {
        Self {
            path: home.join("weekly-overview.json"),
            list_link: format!("{origin}/#ledger"),
            checked: None,
            refusal: None,
        }
    }

    /// Never stops timers: a refusal is logged and the next check tries again.
    pub(crate) async fn run(&mut self, supervisor: &Store) {
        if self.checked.is_some_and(|at| at.elapsed() < CHECK) {
            return;
        }
        self.checked = Some(Instant::now());
        let refusal = self.write(supervisor).await.err();
        if let Some(reason) = refusal.as_ref().filter(|_| refusal != self.refusal) {
            eprintln!(
                "{}",
                serde_json::json!({"event":"weekly_overview_refused","reason":reason})
            );
        }
        self.refusal = refusal;
    }

    async fn write(&self, supervisor: &Store) -> Result<(), String> {
        let bytes = match tokio::fs::read(&self.path).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.kind().to_string()),
        };
        if bytes.trim_ascii().is_empty() {
            return Ok(());
        }
        let setting: WeeklyOverview =
            serde_json::from_slice(&bytes).map_err(|_| "weekly-overview.json is not valid")?;
        supervisor
            .post_weekly_overview(&setting, &self.list_link)
            .await
            .map(drop)
            .map_err(|error| format!("{error:?}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_setting_file_decides_and_an_edit_counts_without_a_restart() {
        let home = std::env::temp_dir().join(format!("weekly-overview-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&home).unwrap();
        let store = Store::open(&home.join("core.sqlite3")).await.unwrap();
        let conversation = store
            .setup("synthetic-weekly-owner", "synthetic-password-hash")
            .await
            .unwrap();
        let owner = store
            .credentials("synthetic-weekly-owner")
            .await
            .unwrap()
            .unwrap()
            .0;
        let token = "d8".repeat(32);
        store.save_session(&token, &owner).await.unwrap();
        let supervisor = store.authorize_timer_supervisor(&token).await.unwrap();
        let mut check = WeeklyOverviewCheck::at(&home, "https://core.example.test");
        let posts = || async {
            store
                .conversation_posts(
                    &token,
                    &owner,
                    &conversation,
                    orkestr_v2_store_sqlite::PostListing::Pending,
                    10,
                )
                .await
                .unwrap()
        };
        let file = home.join("weekly-overview.json");
        // No file and an empty file mean no overview; a wrong one is refused.
        for (content, refused) in [(None, false), (Some(""), false), (Some("{}"), true)] {
            if let Some(content) = content {
                std::fs::write(&file, content).unwrap();
            }
            check.checked = None;
            check.run(&supervisor).await;
            assert_eq!(check.refusal.is_some(), refused, "{content:?}");
            assert!(posts().await.is_empty());
        }
        // Some day of the week is always due when the day starts at 00:00.
        for weekday in 1..=7 {
            let setting = serde_json::json!({"conversation": conversation, "weekday": weekday,
                "minute_of_day": 0, "timezone": "UTC"});
            std::fs::write(&file, setting.to_string()).unwrap();
            check.checked = None;
            check.run(&supervisor).await;
            assert_eq!(check.refusal, None);
        }
        let posts = posts().await;
        assert!((1..=2).contains(&posts.len()), "{posts:?}");
        assert!(posts[0]
            .text
            .ends_with("List: https://core.example.test/#ledger"));
        store.close().await;
        std::fs::remove_dir_all(home).unwrap();
    }
}
