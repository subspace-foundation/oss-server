use oss_server::clientset::names::SHIP_NAMES;
use oss_server::modules::assistant::catalogue::Catalogue;
use oss_server::modules::assistant::prompt::catalogue_text;
use oss_server::modules::zonelink::writes::OwnerPolicy;

#[test]
fn ship_help_supplements_the_owner_limits_and_words() {
    for ship in SHIP_NAMES {
        let (mut policy, warnings) = OwnerPolicy::from_settings(|key| match key {
            "OwnerWrites" => Some("settings".into()),
            "OwnerSettings" => Some(format!("{ship}:InitialGuns int 1 2")),
            _ => None,
        });
        assert!(warnings.is_empty(), "{warnings:?}");
        let label = format!("{ship}.InitialGuns.Label");
        let help = format!("{ship}.InitialGuns.Help");
        assert!(
            policy
                .read_text([
                    (label.as_str(), "Starting guns"),
                    (help.as_str(), "Duel rules")
                ])
                .is_empty()
        );
        let text = catalogue_text(&Catalogue::from_policy(&policy));
        assert!(text.contains(&format!(
            "{ship}:InitialGuns | int 1..2 | Starting guns | Duel rules"
        )));
        assert!(text.contains("Integer 0-3 | Initial level a ship's guns fire"));
        assert!(!text.contains("MaxGuns"));
    }
}
