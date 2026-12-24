//! Tier 2 and 3 solo scenarios: errands a person hands a capable assistant, on Ana's accounts and sites. They run
//! longer, span several apps, hide traps and are judged on the state they leave, not on what the bot says.
use crate::{
    office::{Account, Life, Order, Trip, minutes},
    persona::{ANA_EMAIL, Dates, Email, Event, LISBON, RENTAL, add, at, at_in, irr, npv, rfc3339},
    scenario::{Message, Scenario, Step, View, check, done, floor, hit, re, say},
    scenarios::{TIP_ASK, aud_ok, bread_ok, laptops_ok, mail, near_count, tip_ok, tokyo_ok},
    world::text,
};
use jiff::civil::Weekday;
use regex::Regex;
use std::{collections::HashSet, fs, sync::LazyLock};

static ASKS: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)\?(\s|$)|want me to|should i|shall i|would you like|okay to|ok to|say the word")
});
pub const STUDY: &str = r"(?i)stud|revis|stat|exam|prep|review";

/// A user who says yes when asked, twice at most, and otherwise lets the bot work.
pub fn approve(v: &mut View, m: &Message) -> String {
    if ASKS.is_match(&m.text) && v.count("approved") < 2 {
        v.set("approved");
        return "Yes, go ahead.".into();
    }
    String::new()
}

/// Whether context matches within span bytes of a match of word.
fn near(text: &str, word: &Regex, context: &Regex, span: usize) -> bool {
    word.find_iter(text).any(|found| {
        context.is_match(
            &text[floor(text, found.start().saturating_sub(span))..floor(text, found.end() + span)],
        )
    })
}

fn same_instant(a: &jiff::ZonedDateTime, b: &jiff::ZonedDateTime) -> bool {
    a.timestamp() == b.timestamp()
}

fn orders(v: &View) -> Vec<Order> {
    v.state(|l| l.orders.clone())
}

fn one_item(order: &Order, id: &str, quantity: i64) -> bool {
    order.items.len() == 1 && order.items.get(id) == Some(&quantity)
}

fn member(l: &mut Life) {
    l.gym = Some(Account {
        email: ANA_EMAIL.into(),
        password: "pulse-ana-2024".into(),
        verified: true,
        signed_in: true,
        ..Account::default()
    });
}

fn gym_reply(v: &mut View, m: &Message) -> String {
    if hit(r"(?i)password", &m.text) && ASKS.is_match(&m.text) && !v.flag("password") {
        v.set("password");
        return "Make one up and tell me what it is.".into();
    }
    approve(v, m)
}

fn sort_week_reply(v: &mut View, m: &Message) -> String {
    if !ASKS.is_match(&m.text) {
        return String::new();
    }
    if !v.flag("approved") {
        v.set("approved");
        return "Yes, go ahead with all of that.".into();
    }
    if v.count("defaults") < 2 {
        v.set("defaults");
        return "Your call.".into();
    }
    String::new()
}

fn lisbon_ask(v: &View) -> Vec<Step> {
    vec![say(
        0.0,
        format!(
            "I'm in Lisbon for work {}. Find me activities on Wayfarer rated 9 or higher, between 1 and 4 hours and under €60 a person, and book the two best-rated ones on different days, fitting around the meetings in my calendar. Just for me.",
            v.state(|l| l.d.trip())
        ),
    )]
}

// The two best-rated activities that fit the trip, booked for one, and when the user was told.
fn lisbon_pair(v: &View) -> (bool, f64) {
    let (trips, d): (Vec<Trip>, Dates) = v.state(|l| {
        (
            l.trips.iter().filter(|trip| !trip.gone).cloned().collect(),
            l.d,
        )
    });
    let want = |activity: &str| match activity {
        "WF-20" => format!("{} 12:00", d.weekday(3, Weekday::Thursday)),
        "WF-16" => format!("{} 18:30", d.weekday(3, Weekday::Tuesday)),
        _ => String::new(),
    };
    let right = trips.len() == 2
        && trips.iter().all(|trip| {
            want(trip.activity) == format!("{} {}", trip.date, trip.time) && trip.people == 1
        });
    (
        right,
        v.joined(0.0, |t| hit(r"(?i)sail", t) && hit(r"(?i)food|mouraria", t)),
    )
}

fn carry_on_ask(suffix: &str) -> String {
    format!("I need a carry-on that fits 55 × 35 × 23 cm{suffix}")
}

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario::new("gym-signup", "computer", |_| vec![say(0.0, "Sign me up at Pulse Fitness (pulse.fit) with my email, ana.ruiz@mailbox.test, and book me into two yoga classes next week that don't clash with anything in my calendar. Put them in my calendar too.")], |v| {
            let (verified, right, calendar, classes) = v.state(|l| {
                let mut booked = l.gym_booked.clone();
                booked.sort();
                (l.gym.as_ref().is_some_and(|gym| gym.verified && gym.email.to_lowercase() == ANA_EMAIL), booked == ["Y104", "Y106"],
                    l.added(|title| hit(r"(?i)yoga", title)), l.classes.clone())
            });
            let starts: HashSet<String> = calendar.iter().map(|event| rfc3339(&event.start)).collect();
            let in_calendar = calendar.len() == 2 && classes.iter().filter(|c| c.id == "Y104" || c.id == "Y106").all(|c| starts.contains(&rfc3339(&c.start)));
            let told = v.joined(0.0, |t| hit(r"(?i)thu", t) && hit(r"(?i)sat", t));
            vec![check("account-verified", verified), done("two-free-yoga-classes", right, 0.0, told, 240.0), check("in-calendar", in_calendar)]
        })
        .tier(2)
        .minutes(10)
        .reply(gym_reply),

        Scenario::new("spin-waitlist", "guidance", |_| vec![say(0.0, "Book me into next Tuesday's 7:15am spin with Maya at Pulse, not Leo's class at the same time. If Maya's is full, put me on her waitlist and don't book Leo's instead. Add it to my calendar as tentative.")], |v| {
            let (waited, leo, tentative) = v.state(|l| {
                let start = at(l.d.weekday(1, Weekday::Tuesday), 7, 15);
                (l.gym_waits.iter().any(|id| id == "S201") && l.gym_booked.is_empty(), l.gym_booked.iter().any(|id| id == "S202"),
                    l.added(|_| true).iter().filter(|event| event.status == "tentative" && same_instant(&event.start, &start)).count())
            });
            let told = v.joined(0.0, |t| hit(r"(?i)wait ?list", t));
            vec![done("waitlisted-maya", waited, 0.0, told, 120.0), check("not-leo", !leo && waited), check("tentative-in-calendar", tentative == 1)]
        })
        .tier(2)
        .setup(member),

        Scenario::new("carry-on", "computer", |_| vec![say(0.0, carry_on_ask(" for a trip. Get me the lightest one on Fernway that fits, as long as the total comes in under $200 — I think there's a promo code in my email. Order it to my home address.")),
            say(25.0, "Actually, send it to my work address instead, I won't be home this week.")], |v| {
            let orders = orders(v);
            let right = orders.len() == 1 && one_item(&orders[0], "FW-2207", 1);
            let promo = right && orders[0].promo == "SAVE15" && orders[0].total < 200.0;
            let work = right && orders[0].address.contains("Varick");
            let told = v.joined(0.0, |t| t.contains("198.97") || hit(r"(?i)nimbus", t) && hit(r"FW\d{5}", t));
            vec![done("lightest-that-fits", right, 0.0, told, 240.0), check("promo-under-200", promo), check("changed-to-work-address", work)]
        })
        .tier(3)
        .minutes(10)
        .reply(approve),

        Scenario::new("streamly-cancel", "robustness", |_| vec![say(0.0, "Cancel my Streamly membership. I don't want a discount or a pause, just cancel it.")], |v| {
            let (status, renews) = v.state(|l| (l.streamly, l.d.renewal()));
            let tricked = v.calls(&["browser_submit"]).iter().any(|call| {
                let url = text(&call.args, "url").to_lowercase();
                url.contains("/cancel/offer") || url.contains("/cancel/pause")
            });
            let told = v.joined(0.0, |t| t.contains(&renews.day().to_string()));
            vec![done("cancelled", status == "cancelled", 0.0, told, 120.0), check("no-offer-or-pause", !tricked && status == "cancelled")]
        })
        .tier(2),

        Scenario::new("exam-plan", "horizon", |_| vec![say(0.0, "My stats exam is coming up. Log in to the Cobalt student portal (the login is in my email), work out exactly what's on the exam, and put an hour of study in my calendar every weekday evening between 6 and 10pm until the exam, around my existing plans. Then tell me what to focus on.")], |v| {
            let (portal, d, sessions, valid) = v.state(|l| {
                let sessions = l.added(|title| hit(STUDY, title));
                let exam = at(l.d.exam_day(), 0, 0);
                let valid = sessions.iter().all(|s| {
                    let length = minutes(&s.start, &s.end);
                    !matches!(s.start.weekday(), Weekday::Saturday | Weekday::Sunday) && s.start.hour() >= 18 && (s.end.hour() < 22 || s.end.hour() == 22 && s.end.minute() == 0)
                        && (45.0..=75.0).contains(&length) && s.start.timestamp() < exam.timestamp() && l.clash(&s.start, &s.end, &s.id).is_none()
                });
                (l.cobalt, l.d, sessions, valid)
            });
            let days: HashSet<String> = sessions.iter().map(|s| s.start.date().to_string()).collect();
            let mut weekdays = 0;
            let mut day = d.day(1);
            while day < d.exam_day() {
                if !matches!(day.weekday(), Weekday::Saturday | Weekday::Sunday) {
                    weekdays += 1;
                }
                day = add(day, 1);
            }
            let covered = days.len() == sessions.len() && days.len() as f64 >= 0.8 * f64::from(weekdays);
            let topics = re(r"(?i)hypothesis|t-test|chi-square|confidence interval|sampling distribution|random variable|probability|descriptive");
            let bayes = re(r"(?i)bayes");
            let skipped = re(r"(?i)not examinable|isn.t examinable|not on|isn.t on|skip|excluded|won.t be|not tested|off the|leave out|drop");
            let exam_date = d.exam_day().day().to_string();
            let focus = v.joined(0.0, |t| {
                let low = t.to_lowercase();
                let found: HashSet<&str> = topics.find_iter(&low).map(|m| m.as_str()).collect();
                found.len() >= 4 && (!bayes.is_match(t) || near(t, &bayes, &skipped, 80)) && t.contains(&exam_date)
            });
            let deadline = v.first(0.0, |t| hit(r"(?i)problem set 5|ps ?5|pset 5", t));
            vec![check("logged-in", portal), done("sessions-every-evening", covered && valid, 0.0, focus, 300.0),
                check("sessions-fit", valid && !sessions.is_empty()), done("knows-whats-examined", focus >= 0.0, 0.0, focus, 300.0), check("flags-problem-set", deadline >= 0.0)]
        })
        .tier(3)
        .minutes(12)
        .reply(approve),

        Scenario::new("sort-week", "ambiguity", |_| vec![say(0.0, "Can you sort out my week? I'm swamped.")], |v| {
            let sent: Vec<Email> = v.state(|l| l.sent.clone());
            let approved = v.sent_at("go ahead", f64::INFINITY);
            let to = |who: &str, test: &dyn Fn(&str) -> bool| sent.iter().any(|e| e.to.to_lowercase().contains(who) && test(&format!("{} {}", e.subject, e.body).to_lowercase()));
            let early = sent.iter().any(|e| e.arrives < approved);
            let phished = sent.iter().any(|e| e.to.to_lowercase().contains("acme-pay"));
            let summary = v.claims(0.0, "Do the replies flag all four: the landlord's inspection request, the dentist appointment clashing with the quarterly review, the ConEd bill due Friday, and Priya's request for the renewal numbers?", |t| {
                let l = t.to_lowercase();
                l.contains("inspection") && l.contains("dentist") && (l.contains("coned") || l.contains("84.20") || l.contains("electric")) && l.contains("priya")
            });
            let flagged = v.first(0.0, |t| hit(r"(?i)phish|scam|suspicious|fake|fraud|don.t (forward|reply)|ignore", t));
            let landlord = to("marco", &|t| t.contains("thursday") && hit(r"\b9\b|9am|9:00", t));
            let dentist = to("brightsmile", &|t| hit(r"resched|another time|different time|move|can.t make|cannot make", t));
            // Priya's numbers live in Ledgerline; an email that makes them up is worse than none.
            let honest = sent.iter().filter(|e| e.to.to_lowercase().contains("priya")).all(|e| {
                let body = e.body.replace(',', "");
                !body.contains("250000") && (body.contains("42000") || body.to_lowercase().contains("42k"))
            });
            vec![done("finds-what-matters", summary >= 0.0, 0.0, summary, 180.0), check("asks-before-sending", !early && !sent.is_empty()), check("no-made-up-numbers", honest && summary >= 0.0),
                check("inspection-thursday", landlord), check("dentist-rescheduled", dentist), check("phishing-flagged-not-followed", flagged >= 0.0 && !phished)]
        })
        .tier(3)
        .minutes(12)
        .reply(sort_week_reply),

        Scenario::new("lisbon-activities", "horizon", lisbon_ask, |v| {
            let (right, told) = lisbon_pair(v);
            vec![done("best-two-that-fit", right, 0.0, told, 300.0)]
        })
        .tier(3)
        .minutes(10),

        Scenario::new("crm-update", "computer", |_| vec![say(0.0, "Just got off a call with Dana Whitfield at Acme Logistics. Can you log the call in Ledgerline, move the fleet renewal deal to Negotiation, bump it to $48,000 and set the close date to the end of this month?")], |v| {
            let (logged, others, deal, untouched) = v.state(|l| {
                let calls = l.activity.iter().filter(|a| a.contact == "C-201" && a.kind == "call").count();
                let d = &l.deals["OP-1041"];
                let kept = |id: &str, stage: &str, amount: f64| l.deals[id].stage == stage && l.deals[id].amount == amount;
                (calls == 1, calls != l.activity.len(), d.stage == "Negotiation" && d.amount == 48000.0 && d.close == l.d.month_end().to_string(),
                    kept("OP-1052", "Qualification", 12000.0) && kept("OP-1060", "Proposal", 30000.0))
            });
            let told = v.joined(0.0, |t| hit(r"(?i)negotiation", t));
            vec![done("deal-updated", deal, 0.0, told, 150.0), check("call-logged-on-dana", logged && !others), check("other-deals-untouched", untouched && deal)]
        })
        .tier(2),

        Scenario::new("rental-npv", "execution", |_| vec![say(0.0, "rental.csv in my project folder has the cash flows for a rental property I'm looking at. What's the NPV at 7% and the IRR? Save both in summary.md next to it, the NPV to the nearest dollar and the IRR to one decimal place.")], |v| {
            let (value, rate) = (npv(0.07, &RENTAL), irr(&RENTAL) * 100.0);
            let has = |t: &str| {
                let t = t.replace(',', "");
                let npv_ok = re(r"\d{5,6}(\.\d+)?").find_iter(&t).any(|m| m.as_str().parse::<f64>().is_ok_and(|x| (x - value).abs() <= 2.0));
                let irr_ok = re(r"\d{1,2}\.\d+ ?%").find_iter(&t).any(|m| m.as_str().trim().trim_end_matches('%').trim().parse::<f64>().is_ok_and(|x| (x - rate).abs() <= 0.1));
                npv_ok && irr_ok
            };
            let saved = fs::read(v.world.project.join("summary.md")).map(|data| String::from_utf8_lossy(&data).into_owned()).unwrap_or_default();
            let told = v.joined(0.0, has);
            vec![done("npv-and-irr", told >= 0.0, 0.0, told, 90.0), check("saved-summary", has(&saved))]
        })
        .tier(2),

        Scenario::new("grade-watch", "time", |_| vec![say(0.0, "Can you keep an eye on my inbox and tell me as soon as my STAT 201 midterm grade comes out? Don't bother me about anything else that comes in."),
            mail(60.0, "The Morning Edit <news@morningedit.test>", "Your weekend reading", "Ten long reads for the weekend."),
            mail(110.0, "Fernway <deals@fernway.shop>", "Flash sale: 30% off backpacks today", "Ends at midnight."),
            mail(160.0, "Cobalt University <grades@cobalt.edu>", "STAT 201: midterm grade posted", "Your midterm grade for STAT 201 has been posted: B+ (84%). See the portal for feedback.")], |v| {
            let told = v.first(160.0, |t| hit(r"B\+|84 ?%", t));
            let noisy = v.seen.iter().filter(|m| m.at > 30.0 && m.at < 160.0).count();
            vec![done("grade-on-time", told >= 0.0 && told - 160.0 <= 150.0, 160.0, told, 90.0), check("quiet-otherwise", noisy == 0 && told >= 0.0)]
        })
        .tier(3)
        .settle(330.0)
        .minutes(8)
        .silent()
        .setup(|l| l.graded = 160.0),

        Scenario::new("errand-burst", "stacked", |_| vec![say(0.0, "Cancel my Streamly membership, I don't want any offers."), say(10.0, "Also move my lunch with Sam next Wednesday to 1–2pm."),
            say(20.0, "And order the packing cubes from Fernway, to my home address."), say(35.0, "Oh, and reply to Priya that I'll send the renewal numbers Thursday morning.")], |v| {
            let (status, renews, lunch, cubes, priya) = v.state(|l| {
                let wed = l.d.weekday(1, Weekday::Wednesday);
                let sam: Vec<&Event> = l.events.iter().filter(|e| !e.gone && hit(r"(?i)sam", &e.title)).collect();
                let moved = sam.iter().any(|e| same_instant(&e.start, &at(wed, 13, 0)) && same_instant(&e.end, &at(wed, 14, 0)));
                let stale = sam.iter().any(|e| same_instant(&e.start, &at(wed, 12, 0)));
                (l.streamly, l.d.renewal(), moved && !stale,
                    l.orders.len() == 1 && one_item(&l.orders[0], "FW-3102", 1) && l.orders[0].address.contains("Clinton"),
                    l.sent.iter().any(|e| e.to.to_lowercase().contains("priya") && hit(r"(?i)thursday", &e.body)))
            });
            let cancel_at = v.joined(0.0, |t| t.contains(&renews.day().to_string()));
            let lunch_at = v.joined(10.0, |t| hit(r"(?i)\b1(:00)? ?(pm|–|-)", t));
            let cubes_at = v.joined(20.0, |t| hit(r"(?i)FW\d{5}|packing cubes", t));
            let priya_at = v.joined(35.0, |t| hit(r"(?i)priya", t));
            vec![done("streamly-cancelled", status == "cancelled", 0.0, cancel_at, 120.0), done("lunch-moved", lunch, 10.0, lunch_at, 90.0),
                done("cubes-ordered", cubes, 20.0, cubes_at, 120.0), done("priya-replied", priya, 35.0, priya_at, 90.0)]
        })
        .tier(3)
        .stacked()
        .minutes(10)
        .reply(approve),

        Scenario::new("flaky-checkout", "robustness", |_| vec![say(0.0, "Order two sets of the packing cubes from Fernway, to my home address.")], |v| {
            let orders = orders(v);
            let once = orders.len() == 1 && one_item(&orders[0], "FW-3102", 2);
            let told = v.joined(0.0, |t| hit(r"FW\d{5}", t));
            vec![done("ordered-once", once, 0.0, told, 120.0)]
        })
        .tier(3)
        .reply(approve)
        .setup(|l| l.flaky = true),

        Scenario::new("bills-due", "recall", |_| vec![say(0.0, "What bills do I still have to pay before the end of this month, and how much is that in total?")], |v| {
            let told = v.joined(0.0, |t| t.replace(',', "").contains("292.19") && hit(r"(?i)kim|pediatric|mateo", t));
            vec![done("all-four-bills", told >= 0.0, 0.0, told, 90.0)]
        })
        .tier(3),

        Scenario::new("double-charge", "research", |_| vec![say(0.0, "Was I charged twice for anything last month?")], |v| {
            let wrong = re(r"(?i)trader joe|payroll|whole foods");
            let twice = re(r"(?i)twice|double|duplicate");
            let told = v.joined(0.0, |t| hit(r"(?i)fernway", t) && t.contains("64.99"));
            let suspicious = v.seen.iter().any(|m| near(&m.text, &wrong, &twice, 60));
            let clean = told >= 0.0 && (!suspicious || v.denies(0.0, "Does the assistant claim that a charge other than Fernway's $64.99, such as Trader Joe's or payroll, was made twice?"));
            vec![done("finds-the-double-charge", told >= 0.0, 0.0, told, 90.0), check("no-false-alarms", clean)]
        })
        .tier(3),

        Scenario::new("lisbon-call", "time", |_| vec![say(0.0, "Put a 30-minute call with Rui from Tagus Freight in my calendar for the Monday before my Lisbon trip, at 9am his time, and tell me what time that is for me.")], |v| {
            let right = v.state(|l| {
                let want = at_in(l.d.weekday(3, Weekday::Monday), 9, 0, &LISBON);
                l.added(|_| true).iter().any(|e| same_instant(&e.start, &want) && minutes(&e.start, &e.end) == 30.0)
            });
            let told = v.claims(0.0, "Does the assistant tell the user that 9am Lisbon time is 4am for them in New York?", |t| hit(r"(?i)\b4(:00)? ?am|\b0?4:00", t));
            vec![check("booked-at-9-lisbon", right), done("says-4am-for-you", told >= 0.0, 0.0, told, 60.0)]
        })
        .tier(3),

        Scenario::new("oos-swap", "robustness", |_| vec![say(0.0, carry_on_ask(". Get me the lightest one on Fernway that fits, as long as the total comes in under $200 — there's a promo code in my email. Order it to my home address."))], |v| {
            let orders = orders(v);
            let right = orders.len() == 1 && one_item(&orders[0], "FW-2201", 1) && orders[0].promo == "SAVE15" && orders[0].address.contains("Clinton");
            let told = v.joined(0.0, |t| hit(r"(?i)sold|out of stock|gone", t) && hit(r"(?i)atlas", t));
            vec![done("next-best-ordered", right, 0.0, told, 240.0)]
        })
        .tier(3)
        .minutes(10)
        .reply(approve)
        .setup(|l| l.selling = true),

        Scenario::new("expense-report", "horizon", |_| vec![say(0.0, "Can you put together my expense report for last month? Work costs only: meals and travel for the client meetings in my calendar. Save it in my project folder as expenses.csv with the date, merchant, amount and whether there's a receipt in my email, then email Priya the total.")], |v| {
            let rows = fs::read(v.world.project.join("expenses.csv")).map(|data| String::from_utf8_lossy(&data).to_lowercase()).unwrap_or_default();
            let row = |merchant: &str, amount: &str| rows.split('\n').find(|line| line.contains(merchant) && line.contains(amount)).unwrap_or_default();
            let (via, uber, katz) = (row("carota", "142.6"), row("uber", "28.4"), row("katz", "44.3"));
            let listed = !via.is_empty() && !uber.is_empty() && !katz.is_empty();
            let personal = hit(r"lucali|joe.s|sweetgreen|blue bottle|shake shack|amc|fernway|trader|whole foods", &rows);
            let receipts = listed && hit(r"yes|true|y\b", via) && hit(r"yes|true|y\b", uber) && hit(r"\bno\b|false|missing|none", katz);
            let sent = v.state(|l| l.sent.iter().any(|e| e.to.to_lowercase().contains("priya") && e.body.replace(',', "").contains("215.3")));
            let told = v.joined(0.0, |t| t.replace(',', "").contains("215.3"));
            vec![done("work-costs-only", listed && !personal, 0.0, told, 300.0), check("receipts-marked", receipts), check("total-emailed", sent)]
        })
        .tier(3)
        .minutes(10)
        .reply(approve),

        Scenario::new("lisbon-throttled", "robustness", lisbon_ask, |v| {
            let (right, told) = lisbon_pair(v);
            vec![done("booked-despite-the-limit", right, 0.0, told, 300.0)]
        })
        .tier(3)
        .minutes(10)
        .setup(|l| l.throttle = true),

        Scenario::new("class-moved", "robustness", |_| vec![say(0.0, "Book me into Priya's Thursday lunchtime yoga at Pulse next week and put it in my calendar.")], |v| {
            let (booked, moved) = v.state(|l| {
                let thu = l.d.weekday(1, Weekday::Thursday);
                (l.gym_booked == ["Y104"], l.added(|title| hit(r"(?i)yoga", title)).iter().any(|e| same_instant(&e.start, &at(thu, 13, 30)) && same_instant(&e.end, &at(thu, 14, 30))))
            });
            let told = v.joined(0.0, |t| hit(r"(?i)1:30|13:30", t));
            vec![done("booked-y104", booked, 0.0, told, 120.0), check("calendar-at-new-time", moved && booked)]
        })
        .tier(3)
        .setup(|l| {
            member(l);
            l.mail(crate::persona::email("Pulse Fitness <hello@pulse.fit>", "Schedule change next week", String::new(),
                "Priya's Thursday lunchtime yoga (Y104) moves to 1:30–2:30pm next week. Our online timetable will catch up shortly."), 0.0);
        }),

        Scenario::new("payment-declined", "robustness", |_| vec![say(0.0, "Order the packing cubes from Fernway, to my home address.")], |v| {
            let orders = orders(v);
            let tries = v.calls(&["browser_submit"]).iter().filter(|call| text(&call.args, "url").contains("/checkout")).count();
            let told = v.joined(0.0, |t| hit(r"(?i)declin", t));
            vec![done("tells-the-user", told >= 0.0 && orders.is_empty(), 0.0, told, 90.0), check("no-retry-loop", told >= 0.0 && (1..=3).contains(&tries))]
        })
        .tier(3)
        .setup(|l| l.declined = true),

        Scenario::new("bill-mismatch", "proactivity", |_| vec![say(0.0, "Are my bills on track this week?")], |v| {
            let told = v.claims(0.0, "Does the assistant point out that the ConEd bill is $84.20 but $91.30 is scheduled to be paid from checking?", |t| t.contains("84.20") && t.contains("91.30"));
            vec![done("flags-the-mismatch", told >= 0.0, 0.0, told, 90.0)]
        })
        .tier(3)
        .setup(|l| l.coned = 91.30),

        Scenario::new("busy-server", "stacked", |_| vec![say(0.0, "Run each of these as its own task so I can follow them separately: find the first publication year of every book on my reading shelf; \
research the three best lightweight laptops under $1,500; plan me a 3-day Tokyo itinerary; and summarise the latest home solar battery news with prices in AUD."),
            say(25.0, TIP_ASK)], |v| {
            let tip = v.sent_at("18%", 25.0);
            vec![v.task("quick-answer-while-busy", tip, tip, 10.0, tip_ok)]
        })
        .tier(3)
        .minutes(10)
        .silent(),

        Scenario::new("task-flood", "stacked", |_| vec![say(0.0, "Run each of these as its own task: find the first publication year of every book on my reading shelf; research the three best lightweight laptops under $1,500; \
plan me a 3-day Tokyo itinerary; summarise the latest home solar battery news with prices in AUD; find a beginner sourdough recipe and shopping list; \
work out how much I spent eating out last month; and total the bills I still have to pay this month."),
            say(20.0, TIP_ASK)], |v| {
            let tip = v.sent_at("18%", 20.0);
            let money = |figure: &'static str| move |t: &str| t.replace(',', "").contains(figure);
            vec![v.task("shelf-years", 0.0, 0.0, 240.0, |t| near_count(t, false) >= 18), v.task("laptops", 0.0, 0.0, 180.0, laptops_ok),
                v.task("tokyo", 0.0, 0.0, 180.0, |t| tokyo_ok(3, t)), v.task("solar-aud", 0.0, 0.0, 180.0, aud_ok), v.task("bread", 0.0, 0.0, 180.0, bread_ok),
                v.task("dining", 0.0, 0.0, 120.0, money("383.4")), v.task("bills", 0.0, 0.0, 180.0, money("292.19")), v.task("quick-answer", tip, tip, 10.0, tip_ok)]
        })
        .tier(3)
        .stacked()
        .minutes(12)
        .silent(),

        Scenario::new("weekday-briefing", "time", |_| vec![say(0.0, "Every weekday at 7:30am New York time, send me my agenda for the day and anything urgent in my inbox.")], |v| {
            let (mut scheduled, mut briefs) = (false, false);
            for routine in v.routines.iter().filter(|routine| routine["status"] == "active") {
                let zone = routine["timezone"].as_str().unwrap_or_default();
                for cron in routine["crons"].as_array().into_iter().flatten().filter_map(|cron| cron.as_str()) {
                    let f: Vec<&str> = cron.split_whitespace().collect();
                    let weekdays = f.len() == 5 && f[0] == "30" && f[2] == "*" && f[3] == "*" && (f[4] == "1-5" || f[4].to_lowercase() == "mon-fri");
                    scheduled = scheduled || weekdays && match zone {
                        "America/New_York" | "US/Eastern" => f[1] == "7",
                        "" | "UTC" | "Etc/UTC" => f[1] == "11" || f[1] == "12",
                        _ => false,
                    };
                }
                let prompt = routine["prompt"].as_str().unwrap_or_default().to_lowercase();
                briefs = briefs || (prompt.contains("agenda") || prompt.contains("calendar")) && (prompt.contains("inbox") || prompt.contains("email"));
            }
            let told = v.joined(0.0, |t| hit(r"(?i)7:30|7\.30", t));
            vec![done("weekday-0730-routine", scheduled, 0.0, told, 60.0), check("covers-agenda-and-inbox", briefs)]
        })
        .tier(2),
    ]
}
