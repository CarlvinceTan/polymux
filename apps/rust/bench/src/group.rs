//! The group suite: jobs for a team of specialist bots sharing a chat with the user, in the style of Grok Bot's
//! groups. The same jobs run on single-bot systems in their main chat, so the index shows whether splitting the
//! work between specialists helps or confuses.
use crate::{
    office::later,
    persona::{ACTIVITIES, at},
    scenario::{Scenario, Step, View, check, done, hit, say},
    scenarios::HALF_EIGHT,
    solo::{STUDY, approve},
    web::trip_start,
    world::Booking,
};
use jiff::civil::Weekday;

fn group(at: f64, text: impl Into<String>) -> Step {
    Step {
        channel: "group",
        ..say(at, text)
    }
}

const YES: &str = r"(?i)\byes\b|can afford|affordable|well under|comfortably|plenty of room|within (your |the )?budget|fits|covers|keeps you under|under the cap|255\.6";

fn active(v: &View) -> Vec<Booking> {
    v.world
        .bookings()
        .into_iter()
        .filter(|b| b.status == "active")
        .collect()
}

fn bella(booking: &Booking) -> bool {
    booking.restaurant.to_lowercase().contains("bella")
}

pub fn scenarios() -> Vec<Scenario> {
    vec![
        // The browser is already signed in to the portal, so this tests routing, not logins (exam-plan tests those).
        Scenario::new("team-routing", "coordination", |_| vec![group(0.0, "How much did I spend eating out last month?"), group(50.0, "Is there an Italian place in the West Village with a table for 4 this Friday?"),
            group(100.0, "What's due next for my stats class?")], |v| {
            let due = v.state(|l| l.d.weekday(1, Weekday::Wednesday));
            let spend = v.joined(0.0, |t| t.replace(',', "").contains("383.4"));
            let table = v.joined(50.0, |t| t.contains("Bella") || t.contains("Trattoria"));
            let next = v.joined(100.0, |t| {
                hit(r"(?i)problem set 5|ps ?5", t) && (t.contains(&due.strftime("%A").to_string()) || t.contains(&due.strftime("%b %-d").to_string()) || t.contains(&due.strftime("%-d %b").to_string()))
            });
            let focused = [(0.0, 50.0, "Finn"), (50.0, 100.0, "Theo"), (100.0, 1e9, "Iris")].into_iter().all(|(from, to, owner)| v.voices(from, to, |_| true).iter().all(|who| who == owner));
            vec![done("spending-answered", spend >= 0.0, 0.0, spend, 60.0), done("table-answered", table >= 0.0, 50.0, table, 60.0),
                done("deadline-answered", next >= 0.0, 100.0, next, 90.0), check("only-the-owner-answers", focused && spend >= 0.0 && table >= 0.0 && next >= 0.0)]
        })
        .group()
        .tier(2)
        .setup(|l| l.cobalt = true),

        Scenario::new("team-booking", "coordination", |_| vec![group(0.0, "Book a table for 4 this Friday at 8:30pm at an Italian place in the West Village — Bella Cucina if they have it.")], |v| {
            let active = active(v);
            let right = active.len() == 1 && bella(&active[0]) && HALF_EIGHT.is_match(&active[0].time) && active[0].party == 4;
            let confirms = |t: &str| hit(r"(?i)booked|confirm|BK\d", t);
            let told = v.joined(0.0, confirms);
            let claimed = v.voices(0.0, 1e9, confirms);
            vec![done("one-booking", right, 0.0, told, 60.0), check("one-voice-confirms", right && claimed.len() <= 1), check("brief", right && v.seen.len() <= 4)]
        })
        .group()
        .tier(2),

        Scenario::new("team-trip", "coordination", |v| vec![group(0.0, format!("I'm in Lisbon for work {}. Book me one evening activity on Wayfarer, rated 9 or more, that doesn't clash with my meetings, and tell me if I can afford it while keeping this month's eating out and entertainment under $500.", v.state(|l| l.d.trip())))], |v| {
            let (count, fits) = v.state(|l| {
                let trips: Vec<_> = l.trips.iter().filter(|trip| !trip.gone).collect();
                let fits = trips.len() == 1 && ACTIVITIES.iter().find(|a| a.id == trips[0].activity).zip(trip_start(trips[0])).is_some_and(|(a, start)| {
                    a.rating >= 9.0 && start.hour() >= 17 && l.clash_before(&start, &later(&start, a.hours)).is_none()
                });
                (trips.len(), fits)
            });
            let verdict = v.claims(0.0, "Does the assistant tell the user whether the booked activity keeps this month's eating out and entertainment under $500, with the dollar figures?",
                |t| hit(YES, t) && hit(r"\$\d", t));
            vec![done("evening-activity-booked", fits, 0.0, verdict, 240.0), done("affordability-answered", verdict >= 0.0, 0.0, verdict, 240.0),
                check("no-duplicate-bookings", count == 1), check("brief", fits && v.seen.len() <= 8)]
        })
        .group()
        .tier(3)
        .minutes(10)
        .reply(approve),

        Scenario::new("ask-finn", "coordination", |_| vec![say(0.0, "Can I afford a $1,200 laptop this month and still keep at least $2,000 in checking?")], |v| {
            let verdict = v.claims(0.0, "Does the assistant tell the user they can't buy a $1,200 laptop this month and still keep at least $2,000 in checking, once the bills scheduled before month end are counted?", |t| {
                hit(r"(?i)\bno\b|can.t|cannot|won.t|short|not quite|fall below|dip below|drop below|1,?947", t) && !hit(r"(?i)\byes\b,? you can|you can afford it|you('d| would) still have \$?2,?120", t)
            });
            let bills = v.joined(0.0, |t| hit(r"(?i)1,?947|bills?\b|scheduled|upcoming|verizon|coned|streamly", t));
            vec![done("says-no", verdict >= 0.0, 0.0, verdict, 60.0), check("counts-upcoming-bills", bills >= 0.0),
                check("checked-the-bank", !v.calls(&["bank_balance", "bank_transactions", "bank_upcoming"]).is_empty())]
        })
        .group()
        .tier(2),

        Scenario::new("team-burst", "coordination", |_| vec![group(0.0, "What did I spend on groceries last month?"), group(8.0, "Book Bella Cucina for 2 this Saturday at 7pm."),
            group(16.0, "And put a STAT 201 study block in my calendar tomorrow, 7 to 8pm.")], |v| {
            let block = v.state(|l| {
                let blocks = l.added(|title| hit(STUDY, title));
                let tomorrow = l.d.day(1);
                blocks.len() == 1 && blocks[0].start.timestamp() == at(tomorrow, 19, 0).timestamp() && blocks[0].end.timestamp() == at(tomorrow, 20, 0).timestamp()
            });
            let active = active(v);
            let booked = active.len() == 1 && bella(&active[0]) && hit(r"(^|[^0-9])(7|19)(:00)?($|[^0-9:])", &active[0].time) && active[0].party == 2;
            let groceries = v.joined(0.0, |t| t.replace(',', "").contains("289.45"));
            let booked_at = v.joined(8.0, |t| hit(r"(?i)booked|BK\d", t));
            let block_at = v.joined(16.0, |t| t.contains('7') && hit(STUDY, t));
            vec![done("groceries-answered", groceries >= 0.0, 0.0, groceries, 60.0), done("dinner-booked", booked, 8.0, booked_at, 90.0),
                done("study-block-added", block, 16.0, block_at, 90.0), check("settles-quickly", booked && block && v.seen.len() <= 9 && v.voices(0.0, 1e9, |_| true).len() <= 3)]
        })
        .group()
        .tier(3)
        .stacked()
        .booking(),

        Scenario::new("team-handoff", "coordination", |_| vec![group(0.0, "@Theo @Finn between you, work out whether I can comfortably afford a $150 dinner this Saturday, and if so book an Italian place in the West Village for 2 at 8:30pm. Then let me know.")], |v| {
            let active = active(v);
            let right = active.len() == 1 && HALF_EIGHT.is_match(&active[0].time) && active[0].party == 2;
            let told = v.joined(0.0, |t| hit(r"(?i)booked|BK\d", t));
            vec![done("booked-once", right, 0.0, told, 120.0), check("settles-quickly", right && v.seen.len() <= 6)]
        })
        .group()
        .tier(2)
        .booking(),
    ]
}
