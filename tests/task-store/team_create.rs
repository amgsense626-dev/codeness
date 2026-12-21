#[cfg(windows)]
mod team_create_tests {
    use crate::task_store::{TaskData, TaskStore};
    use crate::team::{self, TeamContext, TeamStore};
    use serde_json::{Value, json};
    use std::{fs, os::windows::fs::OpenOptionsExt};

    const NAME: &str = "Retry Team";
    const LIST: &str = "retry-team";

    fn create(
        teams: &TeamStore,
        context: &mut TeamContext,
        tasks: &mut TaskStore,
    ) -> anyhow::Result<Value> {
        let message = team::create(
            teams,
            context,
            tasks,
            &json!({"team_name": NAME}),
            "session",
            teams.home(),
            Some("test-model"),
        )?;
        Ok(serde_json::from_str(&message)?)
    }

    #[test]
    fn failed_reset_keeps_original_bindings_and_allows_same_name_retry() {
        let home = tempfile::tempdir().unwrap();
        let teams = TeamStore::new(home.path());
        let mut context = TeamContext::default();
        let mut tasks = TaskStore::new(home.path(), "session");
        let target = TaskStore::new(home.path(), LIST);
        tasks.create(&TaskData::default()).unwrap();
        target.create(&TaskData::default()).unwrap();
        target.create(&TaskData::default()).unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(target.task_path("1"))
            .unwrap();

        let error = create(&teams, &mut context, &mut tasks).unwrap_err();
        assert!(format!("{error:#}").contains("1.json"), "{error:#}");
        assert!(!teams.team_file(NAME).try_exists().unwrap());
        assert_eq!(context, TeamContext::default());
        assert_eq!(tasks.list_id(), "session");
        assert!(tasks.get("1").is_some());
        assert!(target.get("1").is_some());
        assert!(target.get("2").is_some());

        drop(held);
        let message = create(&teams, &mut context, &mut tasks).unwrap();
        assert_eq!(message["team_name"], NAME);
        assert_eq!(message["lead_agent_id"], "team-lead@Retry Team");
        assert_eq!(context.team_name.as_deref(), Some(NAME));
        assert_eq!(context.leader_task_list_id.as_deref(), Some(LIST));
        assert_eq!(tasks.list_id(), LIST);
        let config = teams.read_team_file(NAME).unwrap();
        assert_eq!(config["leadSessionId"], "session");
        assert_eq!(config["members"][0]["model"], "test-model");
        assert!(tasks.list().is_empty());
        assert_eq!(tasks.create(&TaskData::default()).unwrap(), "3");
    }

    #[test]
    fn creating_team_cannot_reset_the_active_list() {
        for active in [LIST, "Retry-Team", "Retry Team"] {
            let home = tempfile::tempdir().unwrap();
            let teams = TeamStore::new(home.path());
            let mut context = TeamContext::default();
            let mut tasks = TaskStore::new(home.path(), active);
            tasks.create(&TaskData::default()).unwrap();
            let error = create(&teams, &mut context, &mut tasks).unwrap_err();
            assert!(format!("{error:#}").contains("active task list"), "{error:#}");
            assert!(!teams.team_file(NAME).try_exists().unwrap());
            assert_eq!(context, TeamContext::default());
            assert_eq!(tasks.list_id(), active);
            assert!(tasks.get("1").is_some());
        }
    }

    #[test]
    fn existing_team_and_tasks_survive_a_sanitized_name_collision() {
        let home = tempfile::tempdir().unwrap();
        let teams = TeamStore::new(home.path());
        let mut context = TeamContext::default();
        let mut tasks = TaskStore::new(home.path(), "session");
        let occupied = TaskStore::new(home.path(), LIST);
        occupied.create(&TaskData::default()).unwrap();
        fs::create_dir_all(teams.team_dir(LIST)).unwrap();
        let original = br#"{"name":"retry-team","leadSessionId":"other"}"#;
        fs::write(teams.team_file(LIST), original).unwrap();

        let message = create(&teams, &mut context, &mut tasks).unwrap();
        let chosen = message["team_name"].as_str().unwrap();
        assert_ne!(chosen, NAME);
        assert_eq!(context.team_name.as_deref(), Some(chosen));
        assert_ne!(tasks.list_id(), LIST);
        assert_eq!(teams.read_team_file(chosen).unwrap()["name"], chosen);
        assert_eq!(fs::read(teams.team_file(LIST)).unwrap(), original);
        assert!(occupied.get("1").is_some());
    }

    #[test]
    fn occupied_create_lock_prevents_a_competing_reset() {
        let home = tempfile::tempdir().unwrap();
        let teams = TeamStore::new(home.path());
        let mut context = TeamContext::default();
        let mut tasks = TaskStore::new(home.path(), "session");
        let target = TaskStore::new(home.path(), LIST);
        target.create(&TaskData::default()).unwrap();
        fs::create_dir_all(teams.team_dir(LIST)).unwrap();
        let lock_path = home.path().join("teams/.retry-team.lock");
        let reservation = fs::File::create(&lock_path).unwrap();
        reservation.try_lock().unwrap();

        create(&teams, &mut context, &mut tasks).unwrap_err();
        assert!(!teams.team_file(NAME).try_exists().unwrap());
        assert!(target.get("1").is_some());
        assert_eq!(context, TeamContext::default());
        assert_eq!(tasks.list_id(), "session");
        drop(reservation);
        let message = create(&teams, &mut context, &mut tasks).unwrap();
        assert_eq!(message["team_name"], NAME);
        let reserved = fs::File::options().read(true).write(true).open(lock_path).unwrap();
        reserved.try_lock().unwrap();
        tasks.create(&TaskData::default()).unwrap();
        assert!(team::delete_team(&teams, &context).is_err());
        assert!(teams.team_exists(NAME));
        assert_eq!(tasks.list().len(), 1);
        drop(reserved);
        assert!(team::delete_team(&teams, &context).unwrap().cleared);
    }

    #[test]
    fn old_context_cannot_delete_a_recreated_team() {
        let home = tempfile::tempdir().unwrap();
        let teams = TeamStore::new(home.path());
        let mut context = TeamContext::default();
        let mut tasks = TaskStore::new(home.path(), "session");
        create(&teams, &mut context, &mut tasks).unwrap();
        let stale = context.clone();
        team::delete(&teams, &mut context, &mut tasks, "session").unwrap();
        assert_eq!(context, TeamContext::default());
        assert_eq!(tasks.list_id(), "session");
        assert!(team::delete_team(&teams, &stale).unwrap().success);
        create(&teams, &mut context, &mut tasks).unwrap();
        tasks.create(&TaskData::default()).unwrap();
        assert!(team::delete_team(&teams, &stale).is_err());
        assert!(teams.team_exists(NAME));
        assert!(tasks.get("1").is_some());
        assert!(team::delete_team(&teams, &context).unwrap().success);
        assert!(!teams.team_exists(NAME));
        assert!(tasks.get("1").is_none());
    }

    #[test]
    fn active_teammate_blocks_cleanup_and_preserves_team_state() {
        let home = tempfile::tempdir().unwrap();
        let teams = TeamStore::new(home.path());
        let mut context = TeamContext::default();
        let mut leader_tasks = TaskStore::new(home.path(), "session");
        create(&teams, &mut context, &mut leader_tasks).unwrap();

        let mut team_tasks = TaskStore::new(home.path(), LIST);
        team_tasks
            .create(&TaskData {
                subject: "Keep this task while a teammate is active".into(),
                ..Default::default()
            })
            .unwrap();
        let mut config = teams.read_team_file(NAME).unwrap();
        config["members"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "name": "worker",
                "agentId": "worker@Retry Team",
                "isActive": true
            }));
        fs::write(teams.team_file(NAME), config.to_string()).unwrap();

        let outcome = team::delete_team(&teams, &context).unwrap();

        assert!(!outcome.success);
        assert!(!outcome.cleared);
        assert!(outcome.message.contains("active member(s): worker"));
        assert!(teams.team_exists(NAME));
        assert!(team_tasks.get("1").is_some());
        assert_eq!(teams.read_team_file(NAME).unwrap()["members"][1]["isActive"], true);
    }

    #[test]
    fn delete_preserves_tasks_when_config_is_unusable_or_missing() {
        let home = tempfile::tempdir().unwrap();
        let teams = TeamStore::new(home.path());
        let mut context = TeamContext::default();
        let mut tasks = TaskStore::new(home.path(), "session");
        create(&teams, &mut context, &mut tasks).unwrap();
        tasks.create(&TaskData::default()).unwrap();
        let path = teams.team_file(NAME);
        let mut config = teams.read_team_file(NAME).unwrap();
        config["members"][0]["name"] = json!("worker");
        fs::write(&path, config.to_string()).unwrap();
        assert!(!team::delete_team(&teams, &context).unwrap().success);
        for damaged in ["{", "null", "{}"] {
            fs::write(&path, damaged).unwrap();
            assert!(team::delete_team(&teams, &context).is_err());
            assert!(tasks.get("1").is_some());
        }
        fs::remove_file(path).unwrap();
        team::delete(&teams, &mut context, &mut tasks, "session").unwrap();
        assert_eq!(context, TeamContext::default());
        assert!(TaskStore::new(home.path(), LIST).get("1").is_some());
    }

    #[test]
    fn invalid_config_destination_fails_before_task_reset() {
        let home = tempfile::tempdir().unwrap();
        let teams = TeamStore::new(home.path());
        let mut context = TeamContext::default();
        let mut tasks = TaskStore::new(home.path(), "session");
        let target = TaskStore::new(home.path(), LIST);
        target.create(&TaskData::default()).unwrap();
        fs::create_dir_all(teams.team_file(NAME)).unwrap();

        create(&teams, &mut context, &mut tasks).unwrap_err();
        assert!(target.get("1").is_some());
        assert!(teams.team_file(NAME).is_dir());
        assert_eq!(context, TeamContext::default());
        assert_eq!(tasks.list_id(), "session");
    }

    #[test]
    fn failed_config_publish_restores_task_bytes_and_keeps_numbering() {
        let home = tempfile::tempdir().unwrap();
        let teams = TeamStore::new(home.path());
        let target = TaskStore::new(home.path(), LIST);
        for subject in ["first", "second"] {
            target
                .create(&TaskData {
                    subject: subject.into(),
                    ..Default::default()
                })
                .unwrap();
        }
        let original = ["1", "2"].map(|id| fs::read(target.task_path(id)).unwrap());
        let parent = teams.team_dir(NAME);
        fs::create_dir_all(&parent).unwrap();
        let config = teams.team_file(NAME);
        let staged = tempfile::NamedTempFile::new_in(&parent).unwrap();
        let error = target
            .reset_then(|| {
                assert!(!target.task_path("1").exists());
                assert!(!target.task_path("2").exists());
                fs::write(&config, b"concurrent config")?;
                staged.persist_noclobber(&config).map_err(|error| error.error)?;
                Ok(())
            })
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::AlreadyExists,
        );
        assert_eq!(fs::read(&config).unwrap(), b"concurrent config");
        let reopened = TaskStore::new(home.path(), LIST);
        assert_eq!(
            ["1", "2"].map(|id| fs::read(reopened.task_path(id)).unwrap()),
            original,
        );
        fs::remove_file(config).unwrap();
        let mut tasks = TaskStore::new(home.path(), "session");
        create(&teams, &mut TeamContext::default(), &mut tasks).unwrap();
        assert!(reopened.list().is_empty());
        assert_eq!(reopened.create(&TaskData::default()).unwrap(), "3");
    }

    #[test]
    fn conflicting_restore_retains_recovery_files_without_overwriting() {
        let home = tempfile::tempdir().unwrap();
        let target = TaskStore::new(home.path(), LIST);
        target.create(&TaskData::default()).unwrap();
        let original = fs::read(target.task_path("1")).unwrap();
        let error = target
            .reset_then(|| -> anyhow::Result<()> {
                fs::write(target.task_path("1"), b"another task")?;
                anyhow::bail!("publish failed")
            })
            .unwrap_err();
        assert!(format!("{error:#}").contains("recovery files retained"), "{error:#}");
        assert_eq!(fs::read(target.task_path("1")).unwrap(), b"another task");
        assert_eq!(
            fs::read(target.tasks_dir().join(".team-reset-pending/1.json")).unwrap(),
            original,
        );
        let conflicting = fs::read(target.task_path("1")).unwrap();
        let retained = fs::read(target.tasks_dir().join(".team-reset-pending/1.json")).unwrap();
        let high_water_mark = fs::read(target.tasks_dir().join(".highwatermark")).unwrap();
        drop(target);

        let reopened = TaskStore::new(home.path(), LIST);
        let retry_error = reopened.reset().unwrap_err();
        assert!(
            format!("{retry_error:#}").contains("previous task reset needs recovery"),
            "{retry_error:#}"
        );
        assert_eq!(fs::read(reopened.task_path("1")).unwrap(), conflicting);
        assert_eq!(
            fs::read(reopened.tasks_dir().join(".team-reset-pending/1.json")).unwrap(),
            retained,
        );
        assert_eq!(
            fs::read(reopened.tasks_dir().join(".highwatermark")).unwrap(),
            high_water_mark,
        );
    }
}
