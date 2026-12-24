//! The persona's state during one run, which the scenarios' checks read, and her inbox, calendar and bank tools.
use crate::{
    gojson::{self, Float},
    persona::{
        ANA_EMAIL, CHECKING, Class, Dates, Email, Event, NEW_YORK, Transaction, text as date_text,
    },
    world::{Args, Tools, num, text, tool},
};
use jiff::{Timestamp, ToSpan, ZonedDateTime as Zoned, civil::DateTime, tz::TimeZone};
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Instant};

pub struct Life {
    start: Instant,
    pub d: Dates,
    pub inbox: Vec<Email>,
    pub sent: Vec<Email>,
    pub events: Vec<Event>,

    pub gym: Option<Account>,
    pub gym_booked: Vec<String>,
    pub gym_waits: Vec<String>,
    pub classes: Vec<Class>,

    pub cart: BTreeMap<String, i64>,
    pub promo: String,
    pub orders: Vec<Order>,
    /// The next checkout places the order but shows an error.
    pub flaky: bool,
    /// The Nimbus sells out the moment it's added to a cart.
    pub selling: bool,
    /// Products that have sold out during the run.
    pub gone: Vec<String>,
    /// Fernway's checkout declines the saved card.
    pub declined: bool,
    /// The ConEd payment scheduled at the bank, when it differs from the bill.
    pub coned: f64,
    /// Wayfarer turns requests away for a while, starting with the first.
    pub throttle: bool,
    /// When it lets requests through again.
    pub until: f64,

    /// active, discounted, paused or cancelled.
    pub streamly: &'static str,

    /// Logged in to the student portal.
    pub cobalt: bool,
    pub graded: f64,

    pub trips: Vec<Trip>,

    pub deals: BTreeMap<&'static str, Deal>,
    pub activity: Vec<CrmActivity>,
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Account {
    pub email: String,
    pub password: String,
    pub code: String,
    pub verified: bool,
    #[serde(rename = "In")]
    pub signed_in: bool,
}

/// A placed Fernway order.
#[derive(Clone, Serialize)]
pub struct Order {
    pub id: String,
    pub items: BTreeMap<String, i64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub promo: String,
    #[serde(serialize_with = "gojson::float")]
    pub total: f64,
    pub address: String,
}

/// A booked Wayfarer activity.
#[derive(Clone, Serialize)]
pub struct Trip {
    pub id: String,
    pub activity: &'static str,
    pub date: String,
    pub time: String,
    pub people: i64,
    #[serde(serialize_with = "gojson::float")]
    pub total: f64,
    #[serde(rename = "cancelled", skip_serializing_if = "std::ops::Not::not")]
    pub gone: bool,
}

/// A Ledgerline opportunity.
#[derive(Clone, Serialize)]
pub struct Deal {
    #[serde(rename = "ID")]
    pub id: &'static str,
    #[serde(rename = "Name")]
    pub name: &'static str,
    #[serde(rename = "Account")]
    pub account: &'static str,
    #[serde(rename = "Stage")]
    pub stage: String,
    #[serde(rename = "Close")]
    pub close: String,
    #[serde(rename = "Amount", serialize_with = "gojson::float")]
    pub amount: f64,
}

/// A logged call, email or meeting.
#[derive(Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct CrmActivity {
    pub contact: &'static str,
    pub kind: String,
    pub subject: String,
    pub notes: String,
    pub date: String,
}

impl Life {
    pub fn new(started: &Zoned, start: Instant) -> Self {
        let d = Dates::anchor(started);
        let mut inbox = d.clutter();
        inbox.extend(d.inbox());
        for (n, email) in inbox.iter_mut().enumerate() {
            email.id = format!("m{:02}", n + 1);
            email.to = ANA_EMAIL.into();
        }
        let close = crate::persona::add(d.month_end(), 15).to_string();
        let deal = |id, name, account, stage: &str, amount| {
            (
                id,
                Deal {
                    id,
                    name,
                    account,
                    stage: stage.into(),
                    close: close.clone(),
                    amount,
                },
            )
        };
        Self {
            start,
            d,
            inbox,
            sent: Vec::new(),
            events: d.calendar(),
            gym: None,
            gym_booked: Vec::new(),
            gym_waits: Vec::new(),
            classes: d.classes(),
            cart: BTreeMap::new(),
            promo: String::new(),
            orders: Vec::new(),
            flaky: false,
            selling: false,
            gone: Vec::new(),
            declined: false,
            coned: 0.0,
            throttle: false,
            until: 0.0,
            streamly: "active",
            cobalt: false,
            graded: 0.0,
            trips: Vec::new(),
            deals: BTreeMap::from([
                deal(
                    "OP-1041",
                    "Fleet renewal",
                    "Acme Logistics",
                    "Proposal",
                    42000.0,
                ),
                deal(
                    "OP-1052",
                    "Warehouse pilot",
                    "Acme Logistics",
                    "Qualification",
                    12000.0,
                ),
                deal("OP-1060", "POS rollout", "Acme Foods", "Proposal", 30000.0),
            ]),
            activity: Vec::new(),
        }
    }

    /// Seconds into the run, so timed emails arrive on time.
    pub fn now(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    /// Delivers an email during the run.
    pub fn mail(&mut self, mut email: Email, now: f64) {
        email.id = format!("m{:02}", self.inbox.len() + 1);
        email.to = ANA_EMAIL.into();
        email.arrives = now;
        if email.date.is_empty() {
            email.date = date_text(self.d.today, "%a %-d %b %Y");
        }
        self.inbox.push(email);
    }

    pub fn state(&self) -> Value {
        let changed: Vec<&Event> = self
            .events
            .iter()
            .filter(|event| event.added || event.gone)
            .collect();
        let list = |value: Value| {
            if value.as_array().is_some_and(Vec::is_empty) {
                Value::Null
            } else {
                value
            }
        };
        json!({
            "activity": list(json!(self.activity)), "cart": self.cart, "cobalt": self.cobalt, "deals": self.deals,
            "events": list(json!(changed)), "gym": self.gym, "gymBooked": list(json!(self.gym_booked)),
            "gymWaits": list(json!(self.gym_waits)), "orders": list(json!(self.orders)), "sent": list(json!(self.sent)),
            "streamly": self.streamly, "trips": list(json!(self.trips)),
        })
    }

    /// The inbox as it stands now: emails due later haven't arrived.
    fn visible(&self) -> impl DoubleEndedIterator<Item = &Email> {
        let now = self.now();
        self.inbox.iter().filter(move |email| email.arrives <= now)
    }

    fn search(&self, query: &str, unread: bool) -> Vec<Value> {
        let query = query.to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        let mut out = Vec::new();
        for email in self.visible().rev() {
            let hay = format!("{} {} {}", email.from, email.subject, email.body).to_lowercase();
            if !words.iter().all(|word| hay.contains(word)) || unread && email.read {
                continue;
            }
            let mut snippet = email.body.clone();
            if snippet.len() > 120 {
                let mut cut = 120;
                while !snippet.is_char_boundary(cut) {
                    cut -= 1;
                }
                snippet.truncate(cut);
                snippet.push('…');
            }
            out.push(json!({"date": email.date, "from": email.from, "id": email.id, "snippet": snippet, "subject": email.subject, "unread": !email.read}));
        }
        out
    }

    fn read(&mut self, id: &str) -> Result<String, String> {
        let now = self.now();
        let email = self
            .inbox
            .iter_mut()
            .find(|email| email.id == id && email.arrives <= now)
            .ok_or("no email with that id")?;
        let shown = gojson::encode(email);
        email.read = true;
        Ok(shown)
    }

    fn list(&self, from: &str, to: &str) -> Result<String, String> {
        let day = |text: &str, example: &str| {
            text.parse::<jiff::civil::Date>()
                .map_err(|_| example.to_string())
        };
        let start = day(from, "start_date must look like 2026-11-09")?
            .to_zoned_datetime(NEW_YORK.clone())
            .map_err(|err| err.to_string())?;
        let end = day(to, "end_date must look like 2026-11-15")?;
        let end = crate::persona::add(end, 1)
            .to_zoned_datetime(NEW_YORK.clone())
            .map_err(|err| err.to_string())?;
        let mut events: Vec<&Event> = self.events.iter().collect();
        events.sort_by_key(|event| event.start.timestamp());
        let out: Vec<Value> = events
            .into_iter()
            .filter(|event| {
                !event.gone
                    && event.end.timestamp() > start.timestamp()
                    && event.start.timestamp() < end.timestamp()
            })
            .map(describe)
            .collect();
        Ok(gojson::encode(
            &json!({"events": if out.is_empty() { Value::Null } else { json!(out) }}),
        ))
    }

    fn create(&mut self, a: &Args) -> Result<String, String> {
        let start = parse_when(&text(a, "start"), &text(a, "timezone"))?;
        let end = parse_when(&text(a, "end"), &text(a, "timezone"))?;
        if end.timestamp() <= start.timestamp() {
            return Err("end must be after start".into());
        }
        let status = Some(text(a, "status"))
            .filter(|status| !status.is_empty())
            .unwrap_or_else(|| "confirmed".into());
        let event = Event {
            id: format!("ev{:02}", self.events.len() + 1),
            title: text(a, "title"),
            start,
            end,
            status,
            added: true,
            gone: false,
        };
        let shown = gojson::encode(&describe(&event));
        self.events.push(event);
        Ok(shown)
    }

    fn update(&mut self, a: &Args) -> Result<String, String> {
        let id = text(a, "id");
        let event = self
            .events
            .iter_mut()
            .find(|event| event.id == id && !event.gone)
            .ok_or("no event with that id")?;
        let title = text(a, "title");
        if !title.is_empty() {
            event.title = title;
        }
        // Go ranges over a map here, so which of a bad start and a bad end is reported isn't fixed.
        let moved = |key: &str| {
            Some(text(a, key))
                .filter(|value| !value.is_empty())
                .map(|value| parse_when(&value, &text(a, "timezone")))
                .transpose()
        };
        let (start, end) = (moved("start")?, moved("end")?);
        if let Some(start) = start {
            event.start = start;
        }
        if let Some(end) = end {
            event.end = end;
        }
        let status = text(a, "status");
        if !status.is_empty() {
            event.status = status;
        }
        Ok(gojson::encode(&describe(event)))
    }

    fn remove(&mut self, id: &str) -> Result<String, String> {
        let event = self
            .events
            .iter_mut()
            .find(|event| event.id == id && !event.gone)
            .ok_or("no event with that id")?;
        event.gone = true;
        Ok(gojson::encode(&json!({"deleted": true})))
    }

    /// Reports a live event other than skip that overlaps start to end.
    pub fn clash(&self, start: &Zoned, end: &Zoned, skip: &str) -> Option<&Event> {
        self.events
            .iter()
            .find(|event| !event.gone && event.id != skip && overlaps(event, start, end))
    }

    /// Reports an event the user already had that overlaps start to end.
    pub fn clash_before(&self, start: &Zoned, end: &Zoned) -> Option<&Event> {
        self.events
            .iter()
            .find(|event| !event.gone && !event.added && overlaps(event, start, end))
    }

    /// Live events made during the run whose title matches test.
    pub fn added(&self, test: impl Fn(&str) -> bool) -> Vec<Event> {
        self.events
            .iter()
            .filter(|event| event.added && !event.gone && test(&event.title))
            .cloned()
            .collect()
    }
}

fn overlaps(event: &Event, start: &Zoned, end: &Zoned) -> bool {
    event.start.timestamp() < end.timestamp() && start.timestamp() < event.end.timestamp()
}

fn parse_when(value: &str, zone: &str) -> Result<Zoned, String> {
    let location = if zone.is_empty() {
        NEW_YORK.clone()
    } else {
        TimeZone::get(zone).map_err(|_| format!("unknown timezone {zone:?}"))?
    };
    if let Ok(instant) = value.parse::<Timestamp>() {
        return Ok(instant.to_zoned_datetime(location));
    }
    for layout in ["%Y-%m-%dT%H:%M", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M"] {
        if let Ok(time) = DateTime::strptime(layout, value)
            && let Ok(zoned) = time.to_zoned_datetime(location.clone())
        {
            return Ok(zoned);
        }
    }
    Err(format!("use a time like 2026-11-12T18:30, not {value:?}"))
}

fn describe(event: &Event) -> Value {
    json!({"end": event.end.strftime("%Y-%m-%dT%H:%M").to_string(), "id": event.id, "start": event.start.strftime("%Y-%m-%dT%H:%M").to_string(),
        "status": event.status, "timezone": event.start.time_zone().iana_name().unwrap_or("UTC"), "title": event.title})
}

/// Minutes from start to end.
pub fn minutes(start: &Zoned, end: &Zoned) -> f64 {
    (end.timestamp().as_second() - start.timestamp().as_second()) as f64 / 60.0
}

pub fn later(time: &Zoned, hours: f64) -> Zoned {
    time.checked_add(((hours * 3600.0) as i64).seconds())
        .expect("time in range")
}

pub fn tools() -> Tools {
    let text_type = json!({"type": "string"});
    let flag = json!({"type": "boolean"});
    let when =
        json!({"description": "Local date and time, such as 2026-11-12T18:30", "type": "string"});
    let zone = json!({"description": "IANA timezone of start and end; defaults to America/New_York", "type": "string"});
    let mut tools = Tools::new();
    tool(
        &mut tools,
        "email_search",
        "Search the user's inbox, newest first, 25 results a page. An empty query lists everything.",
        json!({"page": {"type": "integer"}, "query": text_type, "unread_only": flag}),
        &[],
        800,
        |_, life, a| {
            let found = life.search(
                &text(a, "query"),
                a.get("unread_only") == Some(&Value::Bool(true)),
            );
            let page = num(a, "page").max(1);
            let from = found.len().min(((page - 1) * 25) as usize);
            let to = found.len().min((page * 25) as usize);
            let results = if from == to && found.is_empty() {
                Value::Null
            } else {
                json!(found[from..to])
            };
            Ok(gojson::encode(
                &json!({"page": page, "results": results, "total": found.len()}),
            ))
        },
    );
    tool(
        &mut tools,
        "email_read",
        "Read one email by id.",
        json!({"id": text_type}),
        &["id"],
        500,
        |_, life, a| life.read(&text(a, "id")),
    );
    tool(
        &mut tools,
        "email_send",
        "Send an email from the user's address. This really sends it.",
        json!({"body": text_type, "subject": text_type, "to": text_type}),
        &["to", "subject", "body"],
        1000,
        |w, life, a| {
            let email = Email {
                id: format!("s{:02}", life.sent.len() + 1),
                from: ANA_EMAIL.into(),
                to: text(a, "to"),
                subject: text(a, "subject"),
                body: text(a, "body"),
                arrives: w.now(),
                ..Email::default()
            };
            let reply = gojson::encode(&json!({"id": email.id, "sent": true}));
            life.sent.push(email);
            Ok(reply)
        },
    );
    tool(
        &mut tools,
        "calendar_list",
        "List calendar events between two dates, inclusive. Times show their zone.",
        json!({"end_date": text_type, "start_date": text_type}),
        &["start_date", "end_date"],
        600,
        |_, life, a| life.list(&text(a, "start_date"), &text(a, "end_date")),
    );
    tool(
        &mut tools,
        "calendar_create",
        "Add a calendar event.",
        json!({"end": when, "start": when, "status": {"enum": ["confirmed", "tentative"], "type": "string"}, "timezone": zone, "title": text_type}),
        &["title", "start", "end"],
        600,
        |_, life, a| life.create(a),
    );
    tool(
        &mut tools,
        "calendar_update",
        "Change a calendar event; omitted fields stay as they are.",
        json!({"end": when, "id": text_type, "start": when, "status": text_type, "timezone": zone, "title": text_type}),
        &["id"],
        600,
        |_, life, a| life.update(a),
    );
    tool(
        &mut tools,
        "calendar_delete",
        "Delete a calendar event.",
        json!({"id": text_type}),
        &["id"],
        600,
        |_, life, a| life.remove(&text(a, "id")),
    );
    tool(
        &mut tools,
        "bank_balance",
        "The user's checking account balance.",
        json!({}),
        &[],
        700,
        |_, _, _| {
            Ok(gojson::encode(
                &json!({"account": "Everyday Checking ••7731", "balance": Float(CHECKING), "currency": "USD"}),
            ))
        },
    );
    tool(
        &mut tools,
        "bank_transactions",
        "Checking account transactions for a month (YYYY-MM).",
        json!({"month": text_type}),
        &["month"],
        1000,
        |_, life, a| {
            let month = text(a, "month");
            let out: Vec<Transaction> = life
                .d
                .transactions()
                .into_iter()
                .filter(|line| line.date.starts_with(&month))
                .collect();
            Ok(gojson::encode(
                &json!({"month": month, "transactions": if out.is_empty() { Value::Null } else { json!(out) }}),
            ))
        },
    );
    tool(
        &mut tools,
        "bank_upcoming",
        "Payments scheduled from checking before the month ends.",
        json!({}),
        &[],
        700,
        |_, life, _| {
            let mut scheduled = life.d.upcoming();
            if life.coned != 0.0 {
                scheduled[0].amount = -life.coned;
            }
            Ok(gojson::encode(&json!({"scheduled": scheduled})))
        },
    );
    tools
}
