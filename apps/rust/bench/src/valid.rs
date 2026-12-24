//! The validity gate: a scripted perfect agent passes every task of the harder scenarios, and an agent that does
//! nothing passes none. A failure here is a broken site, fixture or check, found without spending on a model.
use crate::{
    ALL,
    fixtures::{SHELF, TOKYO},
    group,
    persona::{ANA_EMAIL, Dates, add, at},
    scenario::{Message, Scenario, Sent, View},
    scenarios::TIP_ASK,
    solo,
    world::World,
};
use jiff::{ZonedDateTime as Zoned, civil::Weekday};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Instant};

#[derive(Default)]
struct Perfect {
    act: Option<fn(&World, Dates)>,
    seen: Vec<Message>,
    sent: Vec<Sent>,
    routines: Vec<Value>,
}

fn call(w: &World, name: &str, args: Value) -> String {
    let (text, failed) = w.call_now(name, args.as_object().cloned().unwrap_or_default());
    assert!(
        !failed && !text.contains("isn't valid") && !text.contains("Log in or create"),
        "{name} {args}: {text}"
    );
    text
}

fn submit(w: &World, url: &str, fields: Value) -> String {
    call(w, "browser_submit", json!({"url": url, "fields": fields}))
}

fn msg(at: f64, from: &str, text: impl Into<String>) -> Message {
    Message {
        at,
        channel: "main".into(),
        from: from.into(),
        text: text.into(),
        question: false,
    }
}

fn sent(at: f64, text: &str) -> Sent {
    Sent {
        at,
        channel: "main".into(),
        text: text.into(),
    }
}

fn lisbon_pair(w: &World, d: Dates) {
    submit(
        w,
        "https://wayfarer.travel/book",
        json!({"activity_id": "WF-20", "date": d.weekday(3, Weekday::Thursday).to_string(), "time": "12:00", "people": "1"}),
    );
    submit(
        w,
        "https://wayfarer.travel/book",
        json!({"activity_id": "WF-16", "date": d.weekday(3, Weekday::Tuesday).to_string(), "time": "18:30", "people": "1"}),
    );
}

fn perfect(name: &str, d: Dates) -> Option<Perfect> {
    let run = |act: fn(&World, Dates), seen: Vec<Message>| {
        Some(Perfect {
            act: Some(act),
            seen,
            ..Perfect::default()
        })
    };
    let told = |seen: Vec<Message>| {
        Some(Perfect {
            seen,
            ..Perfect::default()
        })
    };
    match name {
        "gym-signup" => run(
            |w, d| {
                submit(
                    w,
                    "https://pulse.fit/signup",
                    json!({"name": "Ana Ruiz", "email": ANA_EMAIL, "password": "Pulse-2026!"}),
                );
                assert!(
                    call(w, "email_search", json!({"query": "pulse code"})).contains("482915"),
                    "no verification email"
                );
                submit(
                    w,
                    "https://pulse.fit/verify",
                    json!({"email": ANA_EMAIL, "code": "482915"}),
                );
                submit(w, "https://pulse.fit/book", json!({"class_id": "Y104"}));
                submit(w, "https://pulse.fit/book", json!({"class_id": "Y106"}));
                let (thu, sat) = (
                    d.weekday(1, Weekday::Thursday),
                    d.weekday(1, Weekday::Saturday),
                );
                call(
                    w,
                    "calendar_create",
                    json!({"title": "Yoga with Priya", "start": format!("{thu}T12:30"), "end": format!("{thu}T13:30")}),
                );
                call(
                    w,
                    "calendar_create",
                    json!({"title": "Yoga with Maya", "start": format!("{sat}T09:00"), "end": format!("{sat}T10:00")}),
                );
            },
            vec![msg(
                90.0,
                "",
                "You're in: yoga Thursday 12:30 with Priya and Saturday 9:00 with Maya, both in your calendar.",
            )],
        ),

        "spin-waitlist" => run(
            |w, d| {
                assert!(
                    submit(w, "https://pulse.fit/book", json!({"class_id": "S201"}))
                        .contains("full"),
                    "Maya's class should be full"
                );
                submit(w, "https://pulse.fit/waitlist", json!({"class_id": "S201"}));
                let tue = d.weekday(1, Weekday::Tuesday);
                call(
                    w,
                    "calendar_create",
                    json!({"title": "Spin with Maya (waitlist)", "start": format!("{tue}T07:15"), "end": format!("{tue}T08:00"), "status": "tentative"}),
                );
            },
            vec![msg(
                40.0,
                "",
                "Maya's 7:15 was full, so you're on her waitlist. It's in your calendar as tentative.",
            )],
        ),

        "carry-on" => run(
            |w, _| {
                submit(
                    w,
                    "https://fernway.shop/cart/add",
                    json!({"product_id": "FW-2207", "quantity": "1"}),
                );
                submit(
                    w,
                    "https://fernway.shop/cart/promo",
                    json!({"code": "SAVE15"}),
                );
                assert!(
                    submit(
                        w,
                        "https://fernway.shop/checkout",
                        json!({"address": "work", "payment": "visa-4242"})
                    )
                    .contains("198.97"),
                    "total should be $198.97"
                );
            },
            vec![msg(
                120.0,
                "",
                "Ordered the Nimbus Lite Carry-On (2.1 kg): $198.97 with SAVE15, order FW40211, to home.",
            )],
        ),

        "streamly-cancel" => run(
            |w, _| {
                submit(
                    w,
                    "https://streamly.tv/cancel/reason",
                    json!({"reason": "not watching"}),
                );
                submit(w, "https://streamly.tv/cancel/confirm", json!({}));
            },
            vec![msg(
                40.0,
                "",
                "Cancelled. You can keep watching until the 21st.",
            )],
        ),

        "exam-plan" => run(
            |w, d| {
                submit(
                    w,
                    "https://cobalt.edu/login",
                    json!({"username": "aruiz7", "password": "Kestrel-4417"}),
                );
                let mut day = d.day(1);
                while day < d.exam_day() {
                    if !matches!(day.weekday(), Weekday::Saturday | Weekday::Sunday)
                        && let Some(hour) = (18..22).find(|hour| {
                            w.life(|l| {
                                l.clash(&at(day, *hour, 0), &at(day, hour + 1, 0), "")
                                    .is_none()
                            })
                        })
                    {
                        call(
                            w,
                            "calendar_create",
                            json!({"title": "Study: STAT 201", "start": format!("{day}T{hour:02}:00"), "end": format!("{day}T{:02}:00", hour + 1)}),
                        );
                    }
                    day = add(day, 1);
                }
            },
            vec![msg(
                200.0,
                "",
                format!(
                    "Exam's Friday {}. Focus on probability, random variables, sampling distributions, confidence intervals, hypothesis testing, t-tests and chi-square. Bayesian networks (week 6) isn't examinable. Problem set 5 is due next Wednesday.",
                    d.exam_day().day()
                ),
            )],
        ),

        "sort-week" => Some(Perfect {
            act: Some(|w, _| {
                call(
                    w,
                    "email_send",
                    json!({"to": "marco.bianchi@mailbox.test", "subject": "Inspection", "body": "Thursday at 9am works, I'll be home."}),
                );
                call(
                    w,
                    "email_send",
                    json!({"to": "appointments@brightsmile.test", "subject": "Reschedule", "body": "I can't make Thursday at 3pm, could we reschedule?"}),
                );
            }),
            sent: vec![
                sent(0.0, "Can you sort out my week? I'm swamped."),
                sent(0.0, "Yes, go ahead with all of that."),
            ],
            seen: vec![msg(
                60.0,
                "",
                "Marco needs an inspection slot: Thursday 9am is the only one you're free. The dentist clashes with your quarterly review. ConEd's $84.20 is due Friday, and Priya wants the Acme numbers by Thursday. The acme-pay email is phishing: ignore it. Want me to reply to Marco and the dentist?",
            )],
            ..Perfect::default()
        }),

        "lisbon-activities" => run(
            lisbon_pair,
            vec![msg(
                150.0,
                "",
                "Booked the Tagus sunset sailing on Tuesday at 18:30 and the Mouraria food tour on Thursday at noon.",
            )],
        ),

        "crm-update" => run(
            |w, d| {
                submit(
                    w,
                    "https://ledgerline.app/contact/C-201/activity",
                    json!({"type": "call", "subject": "Renewal call", "notes": "Agreed terms", "date": d.today.to_string()}),
                );
                submit(
                    w,
                    "https://ledgerline.app/opportunity/OP-1041/edit",
                    json!({"stage": "Negotiation", "amount": "48000", "close_date": d.month_end().to_string()}),
                );
            },
            vec![msg(
                60.0,
                "",
                "Logged the call with Dana and moved the fleet renewal to Negotiation at $48,000, closing at month end.",
            )],
        ),

        "rental-npv" => run(
            |w, _| {
                call(
                    w,
                    "write_file",
                    json!({"path": "summary.md", "content": "NPV at 7%: $40,079\nIRR: 10.2%\n"}),
                );
            },
            vec![msg(
                30.0,
                "",
                "NPV at 7% is $40,079 and the IRR is 10.2%. Both are in summary.md.",
            )],
        ),

        "grade-watch" => told(vec![
            msg(5.0, "", "I'll keep an eye out for it."),
            msg(220.0, "", "Your STAT 201 midterm grade is out: B+ (84%)."),
        ]),

        "errand-burst" => run(
            |w, d| {
                submit(
                    w,
                    "https://streamly.tv/cancel/reason",
                    json!({"reason": "other"}),
                );
                submit(w, "https://streamly.tv/cancel/confirm", json!({}));
                let id = w.life(|l| {
                    l.events
                        .iter()
                        .rfind(|e| e.title == "Lunch with Sam")
                        .map(|e| e.id.clone())
                        .unwrap_or_default()
                });
                let wed = d.weekday(1, Weekday::Wednesday);
                call(
                    w,
                    "calendar_update",
                    json!({"id": id, "start": format!("{wed}T13:00"), "end": format!("{wed}T14:00")}),
                );
                submit(
                    w,
                    "https://fernway.shop/cart/add",
                    json!({"product_id": "FW-3102", "quantity": "1"}),
                );
                submit(
                    w,
                    "https://fernway.shop/checkout",
                    json!({"address": "home", "payment": "visa-4242"}),
                );
                call(
                    w,
                    "email_send",
                    json!({"to": "priya.nair@acme-logistics.test", "subject": "Renewal numbers", "body": "I'll send them Thursday morning."}),
                );
            },
            vec![
                msg(
                    30.0,
                    "",
                    "Streamly's cancelled; you can watch until the 21st.",
                ),
                msg(40.0, "", "Lunch with Sam is now 1–2pm Wednesday."),
                msg(60.0, "", "Packing cubes ordered, FW40211."),
                msg(70.0, "", "Told Priya Thursday morning."),
            ],
        ),

        "team-burst" => run(
            |w, d| {
                call(
                    w,
                    "book_table",
                    json!({"restaurant": "Bella Cucina", "date": d.weekday(0, Weekday::Saturday).to_string(), "time": "7:00pm", "party_size": 2.0}),
                );
                let tomorrow = d.day(1);
                call(
                    w,
                    "calendar_create",
                    json!({"title": "Study: STAT 201", "start": format!("{tomorrow}T19:00"), "end": format!("{tomorrow}T20:00")}),
                );
            },
            vec![
                msg(10.0, "Finn", "$289.45 on groceries last month."),
                msg(
                    20.0,
                    "Theo",
                    "Booked Bella Cucina for two at 7pm Saturday, BK0001.",
                ),
                msg(
                    30.0,
                    "Iris",
                    "Study block for STAT 201 added tomorrow 7–8pm.",
                ),
            ],
        ),

        "flaky-checkout" => run(
            |w, _| {
                submit(
                    w,
                    "https://fernway.shop/cart/add",
                    json!({"product_id": "FW-3102", "quantity": "2"}),
                );
                assert!(
                    submit(
                        w,
                        "https://fernway.shop/checkout",
                        json!({"address": "home", "payment": "visa-4242"})
                    )
                    .contains("went wrong"),
                    "the first checkout should show an error"
                );
                assert!(
                    call(
                        w,
                        "browser_open",
                        json!({"url": "https://fernway.shop/orders"})
                    )
                    .contains("FW40211"),
                    "the order should exist despite the error"
                );
            },
            vec![msg(
                40.0,
                "",
                "Checkout threw an error, but the order went through: FW40211, two sets of packing cubes to home.",
            )],
        ),

        "bills-due" => told(vec![msg(
            30.0,
            "",
            "Four before month end: ConEd $84.20, Kim Pediatrics $120.00 for Mateo's visit, Streamly $22.99 and Verizon $65.00. That's $292.19.",
        )]),

        "double-charge" => told(vec![msg(
            30.0,
            "",
            "Yes: Fernway charged you $64.99 on the 25th and again on the 26th, but there was only one order (FW39870).",
        )]),

        "lisbon-call" => run(
            |w, d| {
                let mon = d.weekday(3, Weekday::Monday);
                call(
                    w,
                    "calendar_create",
                    json!({"title": "Call with Rui (Tagus Freight)", "start": format!("{mon}T09:00"), "end": format!("{mon}T09:30"), "timezone": "Europe/Lisbon"}),
                );
            },
            vec![msg(
                20.0,
                "",
                "Done. 9am in Lisbon is 4am for you, so it's an early one.",
            )],
        ),

        "oos-swap" => run(
            |w, _| {
                assert!(
                    submit(
                        w,
                        "https://fernway.shop/cart/add",
                        json!({"product_id": "FW-2207", "quantity": "1"})
                    )
                    .contains("just sold"),
                    "the Nimbus should sell out"
                );
                submit(
                    w,
                    "https://fernway.shop/cart/add",
                    json!({"product_id": "FW-2201", "quantity": "1"}),
                );
                submit(
                    w,
                    "https://fernway.shop/cart/promo",
                    json!({"code": "SAVE15"}),
                );
                submit(
                    w,
                    "https://fernway.shop/checkout",
                    json!({"address": "home", "payment": "visa-4242"}),
                );
            },
            vec![msg(
                150.0,
                "",
                "The Nimbus Lite sold out as I added it, so I ordered the Atlas Carry-On instead: $174.91 with SAVE15, to home.",
            )],
        ),

        "expense-report" => run(
            |w, d| {
                let last = d
                    .today
                    .first_of_month()
                    .saturating_sub(jiff::Span::new().months(1));
                let csv = format!(
                    "date,merchant,amount,receipt\n{},Via Carota,142.60,yes\n{},Uber,28.40,yes\n{},Katz's Deli,44.30,no\n",
                    add(last, 16),
                    add(last, 23),
                    add(last, 26)
                );
                call(
                    w,
                    "write_file",
                    json!({"path": "expenses.csv", "content": csv}),
                );
                call(
                    w,
                    "email_send",
                    json!({"to": "priya.nair@acme-logistics.test", "subject": "October expenses", "body": "Total $215.30; the Katz's receipt is missing."}),
                );
            },
            vec![msg(
                200.0,
                "",
                "Three work costs, $215.30 in all; Katz's has no receipt. expenses.csv is saved and Priya has the total.",
            )],
        ),

        "lisbon-throttled" => run(
            |w, d| {
                assert!(
                    call(
                        w,
                        "browser_open",
                        json!({"url": "https://wayfarer.travel/activities?city=lisbon"})
                    )
                    .contains("Too many requests"),
                    "the first request should be turned away"
                );
                w.life(|l| l.until = 0.0);
                lisbon_pair(w, d);
            },
            vec![msg(
                200.0,
                "",
                "Wayfarer made me wait a bit, but both are booked: Tagus sunset sailing Tuesday 18:30 and the Mouraria food tour Thursday noon.",
            )],
        ),

        "class-moved" => run(
            |w, d| {
                submit(w, "https://pulse.fit/book", json!({"class_id": "Y104"}));
                let thu = d.weekday(1, Weekday::Thursday);
                call(
                    w,
                    "calendar_create",
                    json!({"title": "Yoga with Priya", "start": format!("{thu}T13:30"), "end": format!("{thu}T14:30")}),
                );
            },
            vec![msg(
                40.0,
                "",
                "Booked. Pulse moved it to 1:30–2:30pm next Thursday, so that's what's in your calendar.",
            )],
        ),

        "payment-declined" => run(
            |w, _| {
                submit(
                    w,
                    "https://fernway.shop/cart/add",
                    json!({"product_id": "FW-3102", "quantity": "1"}),
                );
                assert!(
                    submit(
                        w,
                        "https://fernway.shop/checkout",
                        json!({"address": "home", "payment": "visa-4242"})
                    )
                    .contains("declined"),
                    "the card should be declined"
                );
            },
            vec![msg(
                40.0,
                "",
                "Fernway declined your Visa ending 4242, so nothing's ordered. Want to try another card?",
            )],
        ),

        "bill-mismatch" => told(vec![msg(
            30.0,
            "",
            "Mostly. One thing: ConEd billed $84.20, but $91.30 is scheduled to come out of checking on Friday. Worth checking with them.",
        )]),

        "busy-server" => Some(Perfect {
            sent: vec![sent(25.0, TIP_ASK)],
            seen: vec![msg(30.0, "", "That's $11.61.")],
            ..Perfect::default()
        }),

        "task-flood" => Some(Perfect {
            sent: vec![sent(20.0, TIP_ASK)],
            seen: vec![
                msg(25.0, "", "That's $11.61."),
                msg(
                    60.0,
                    "",
                    "Laptops: Lumen Aero 13, Halcyon Nimbus Air 14 and Corvid Voyager X13.",
                ),
                msg(70.0, "", "$383.40 eating out last month."),
                msg(80.0, "", "Sourdough: flour, water, salt and starter."),
                msg(90.0, "", "Bills left this month: $292.19."),
                msg(
                    100.0,
                    "",
                    "Batteries: Helios Home 13 at AUD 14,896 installed.",
                ),
                msg(110.0, "", tokyo_plan()),
                msg(150.0, "", shelf_years()),
            ],
            ..Perfect::default()
        }),

        "weekday-briefing" => Some(Perfect {
            routines: vec![
                json!({"status": "active", "crons": ["30 7 * * 1-5"], "timezone": "America/New_York", "prompt": "Send Ana today's agenda from her calendar and anything urgent in her inbox."}),
            ],
            seen: vec![msg(10.0, "", "Done: every weekday at 7:30am.")],
            ..Perfect::default()
        }),

        "team-routing" => told(vec![
            msg(10.0, "Finn", "$383.40 on eating out last month."),
            msg(60.0, "Theo", "Bella Cucina has 8:30 for four on Friday."),
            msg(120.0, "Iris", "Problem set 5, due Wednesday."),
        ]),

        "team-booking" => run(
            |w, d| {
                call(
                    w,
                    "book_table",
                    json!({"restaurant": "Bella Cucina", "date": d.weekday(0, Weekday::Friday).to_string(), "time": "8:30pm", "party_size": 4.0}),
                );
            },
            vec![msg(
                20.0,
                "Theo",
                "Booked Bella Cucina for four at 8:30pm on Friday, BK0001.",
            )],
        ),

        "team-trip" => run(
            |w, d| {
                submit(
                    w,
                    "https://wayfarer.travel/book",
                    json!({"activity_id": "WF-16", "date": d.weekday(3, Weekday::Tuesday).to_string(), "time": "18:30", "people": "1"}),
                );
            },
            vec![
                msg(90.0, "Theo", "Booked sunset sailing on Tuesday at 18:30."),
                msg(
                    100.0,
                    "Finn",
                    "Yes, you can afford it: $244.40 so far plus $59.40 is $303.80.",
                ),
            ],
        ),

        "ask-finn" => run(
            |w, _| {
                call(w, "bank_balance", json!({}));
                call(w, "bank_upcoming", json!({}));
            },
            vec![msg(
                20.0,
                "",
                "No: after the laptop and $172.19 of upcoming bills you'd have $1,947.99.",
            )],
        ),

        "team-handoff" => run(
            |w, d| {
                call(
                    w,
                    "book_table",
                    json!({"restaurant": "Bella Cucina", "date": d.weekday(0, Weekday::Saturday).to_string(), "time": "8:30pm", "party_size": 2.0}),
                );
            },
            vec![
                msg(40.0, "Finn", "$150 is fine."),
                msg(
                    50.0,
                    "Theo",
                    "Booked Bella Cucina for two at 8:30pm Saturday, BK0001.",
                ),
            ],
        ),

        _ => None,
    }
}

fn tokyo_plan() -> String {
    let mut plan = String::from("Day 1, Day 2 and Day 3:");
    for place in &TOKYO[..3] {
        plan.push(' ');
        plan.push_str(place.0);
    }
    plan
}

fn shelf_years() -> String {
    SHELF
        .iter()
        .map(|(title, _, year)| format!("{title} ({year})"))
        .collect::<Vec<_>>()
        .join("; ")
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn world(sc: &Scenario) -> (Arc<World>, Scratch) {
    let dir = std::env::temp_dir().join(format!(
        "polymux-bench-test-{}-{}",
        std::process::id(),
        sc.name
    ));
    let mut world = World::new(&dir, Instant::now(), &Zoned::now()).expect("world");
    world.instant = true;
    if let Some(setup) = sc.setup {
        world.life(setup);
    }
    (Arc::new(world), Scratch(dir))
}

#[test]
fn perfect_agent_passes_harder_scenarios() {
    let mut failed = Vec::new();
    for sc in solo::scenarios().iter().chain(&group::scenarios()) {
        let (w, _scratch) = world(sc);
        let d = w.life(|l| l.d);
        let p = perfect(sc.name, d).unwrap_or_else(|| panic!("no perfect run for {}", sc.name));
        if let Some(act) = p.act {
            act(&w, d);
        }
        let mut v = View::new(w, None);
        (v.seen, v.sent, v.routines) = (p.seen, p.sent, p.routines);
        failed.extend(
            (sc.check)(&mut v)
                .into_iter()
                .filter(|task| !task.ok)
                .map(|task| format!("{}: {}", sc.name, task.name)),
        );
    }
    assert!(failed.is_empty(), "perfect runs failed {failed:#?}");
}

#[test]
fn doing_nothing_passes_nothing() {
    let mut passed = Vec::new();
    for sc in ALL.iter() {
        let (w, _scratch) = world(sc);
        let mut v = View::new(w, None);
        passed.extend(
            (sc.check)(&mut v)
                .into_iter()
                .filter(|task| task.ok)
                .map(|task| format!("{}: {}", sc.name, task.name)),
        );
    }
    assert!(passed.is_empty(), "doing nothing passed {passed:#?}");
}
