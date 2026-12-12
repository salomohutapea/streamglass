//! Which cards each device section shows and how they are grouped into rows.
//!
//! The views only turn a plan into elements, so the layout decisions live here as plain data
//! and are tested without a window: a row never mixes a short card with a tall one by accident,
//! full-width cards sit alone, and a missing capability removes its card instead of leaving a
//! hole.

use streamglass_platform::device_control::Capability;

/// A card on the Overview page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverviewCard {
    Device,
    App,
    Permissions,
    Link,
    Notification,
    Media,
    Apps,
}

/// A card on the Simulate page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimulateCard {
    Location,
    PhoneNetwork,
    Accessibility,
    NetworkSpeed,
}

/// What the Overview needs to know about the device in view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverviewFacts {
    pub booted: bool,
    /// The device lists apps and one is picked, so app cards make sense.
    pub app_in_focus: bool,
    pub permissions: bool,
    pub open_url: bool,
    pub push: bool,
}

impl OverviewFacts {
    /// Facts for a device that answers `supports`, with the given run state.
    #[must_use]
    pub fn new(booted: bool, app_in_focus: bool, supports: impl Fn(Capability) -> bool) -> Self {
        Self {
            booted,
            app_in_focus: booted && app_in_focus,
            permissions: supports(Capability::Permissions),
            open_url: supports(Capability::OpenUrl),
            push: supports(Capability::Push),
        }
    }
}

/// Rows of cards below the stat tiles. Cards in one row share its height.
#[must_use]
pub fn overview_rows(facts: OverviewFacts) -> Vec<Vec<OverviewCard>> {
    let mut rows = vec![vec![OverviewCard::Device]];
    if facts.booted {
        rows[0].push(OverviewCard::App);
    }
    let mut utility = Vec::new();
    if facts.app_in_focus && facts.permissions {
        utility.push(OverviewCard::Permissions);
    }
    if facts.booted && facts.open_url {
        utility.push(OverviewCard::Link);
    }
    if !utility.is_empty() {
        rows.push(utility);
    }
    if facts.app_in_focus && facts.push {
        rows.push(vec![OverviewCard::Notification]);
    }
    rows.push(if facts.booted {
        vec![OverviewCard::Media, OverviewCard::Apps]
    } else {
        vec![OverviewCard::Apps]
    });
    rows
}

/// What the Simulate page needs to know about the device in view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimulateFacts {
    pub booted: bool,
    pub location: bool,
    pub phone_network: bool,
    pub accessibility: bool,
}

impl SimulateFacts {
    #[must_use]
    pub fn new(booted: bool, supports: impl Fn(Capability) -> bool) -> Self {
        Self {
            booted,
            location: supports(Capability::Location),
            phone_network: supports(Capability::AirplaneMode)
                || supports(Capability::EmulatorNetwork),
            accessibility: supports(Capability::Accessibility),
        }
    }
}

/// Location is wide and tall, so it gets a row of its own; the short cards share the next one.
#[must_use]
pub fn simulate_rows(facts: SimulateFacts) -> Vec<Vec<SimulateCard>> {
    let mut rows = Vec::new();
    let mut short = Vec::new();
    if facts.booted {
        if facts.location {
            rows.push(vec![SimulateCard::Location]);
        }
        if facts.phone_network {
            short.push(SimulateCard::PhoneNetwork);
        }
        if facts.accessibility {
            short.push(SimulateCard::Accessibility);
        }
    }
    short.push(SimulateCard::NetworkSpeed);
    rows.push(short);
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    const IOS: &[Capability] = &[
        Capability::Power,
        Capability::OpenUrl,
        Capability::Push,
        Capability::Permissions,
        Capability::Location,
        Capability::Accessibility,
    ];
    const ANDROID: &[Capability] = &[
        Capability::Power,
        Capability::OpenUrl,
        Capability::Push,
        Capability::Permissions,
        Capability::Location,
        Capability::AirplaneMode,
        Capability::EmulatorNetwork,
        Capability::Accessibility,
    ];

    fn has(set: &'static [Capability]) -> impl Fn(Capability) -> bool {
        move |c| set.contains(&c)
    }

    #[test]
    fn running_phone_with_an_app_gets_the_full_overview() {
        let rows = overview_rows(OverviewFacts::new(true, true, has(IOS)));
        use OverviewCard::*;
        assert_eq!(
            rows,
            vec![
                vec![Device, App],
                vec![Permissions, Link],
                vec![Notification],
                vec![Media, Apps],
            ]
        );
    }

    #[test]
    fn stopped_device_shows_only_its_power_card_and_the_app_list() {
        let rows = overview_rows(OverviewFacts::new(false, true, has(IOS)));
        assert_eq!(
            rows,
            vec![vec![OverviewCard::Device], vec![OverviewCard::Apps]]
        );
    }

    #[test]
    fn without_a_picked_app_the_app_cards_drop_out_but_links_stay() {
        let rows = overview_rows(OverviewFacts::new(true, false, has(IOS)));
        use OverviewCard::*;
        assert_eq!(rows, vec![vec![Device, App], vec![Link], vec![Media, Apps]]);
    }

    #[test]
    fn a_missing_capability_removes_its_card_instead_of_leaving_a_gap() {
        let no_permissions: &'static [Capability] = &[Capability::OpenUrl, Capability::Push];
        let rows = overview_rows(OverviewFacts::new(true, true, has(no_permissions)));
        assert!(
            rows.iter()
                .flatten()
                .all(|c| *c != OverviewCard::Permissions)
        );
        assert!(rows.iter().all(|row| !row.is_empty()));
    }

    #[test]
    fn android_and_iphone_overviews_have_the_same_shape() {
        let ios = overview_rows(OverviewFacts::new(true, true, has(IOS)));
        let android = overview_rows(OverviewFacts::new(true, true, has(ANDROID)));
        assert_eq!(ios, android);
    }

    #[test]
    fn no_row_is_empty_and_no_card_repeats() {
        for booted in [false, true] {
            for focus in [false, true] {
                let rows = overview_rows(OverviewFacts::new(booted, focus, has(ANDROID)));
                let cards: Vec<_> = rows.iter().flatten().collect();
                assert!(rows.iter().all(|row| !row.is_empty() && row.len() <= 2));
                for (ix, card) in cards.iter().enumerate() {
                    assert!(!cards[ix + 1..].contains(card), "{card:?} repeats");
                }
            }
        }
    }

    #[test]
    fn simulate_gives_location_its_own_row_and_pairs_the_short_cards() {
        use SimulateCard::*;
        let ios = simulate_rows(SimulateFacts::new(true, has(IOS)));
        assert_eq!(ios, vec![vec![Location], vec![Accessibility, NetworkSpeed]]);
        let android = simulate_rows(SimulateFacts::new(true, has(ANDROID)));
        assert_eq!(
            android,
            vec![
                vec![Location],
                vec![PhoneNetwork, Accessibility, NetworkSpeed]
            ]
        );
    }

    #[test]
    fn simulate_always_offers_network_speed_even_without_a_device() {
        let rows = simulate_rows(SimulateFacts::new(false, has(IOS)));
        assert_eq!(rows, vec![vec![SimulateCard::NetworkSpeed]]);
    }
}
