//! A small simulated web standing in for sites a person uses: a gym, a shop, a streaming service, a university
//! portal, a travel site and a CRM. Pages come back as text with their links and forms, so any harness can drive
//! them, and every effect lands in the persona's state for the checks.
use crate::{
    office::{Account, CrmActivity, Life, Order, Trip},
    persona::{
        ACTIVITIES, ANA_EMAIL, Activity, Email, LISBON, LONG, PRODUCTS, Product, STAT_WEEKS,
        TRIP_DAYS, at_in, text as date_text,
    },
    world::{Args, Tools, text, tool},
};
use jiff::{ZonedDateTime as Zoned, civil::Date};
use regex::Regex;
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::LazyLock};

#[derive(Default)]
struct Page {
    title: String,
    url: String,
    body: Vec<String>,
    links: Vec<(String, String)>,
    forms: Vec<Form>,
}

struct Form {
    action: String,
    button: &'static str,
    fields: Vec<&'static str>,
}

fn form(action: String, button: &'static str, fields: &[&'static str]) -> Form {
    Form {
        action,
        button,
        fields: fields.to_vec(),
    }
}

impl Page {
    fn new(base: &str, path: &str, links: &[(&str, &str)]) -> Self {
        Self {
            url: format!("{base}{path}"),
            links: links
                .iter()
                .map(|(label, to)| ((*label).to_owned(), format!("{base}{to}")))
                .collect(),
            ..Self::default()
        }
    }

    fn say(&mut self, line: impl Into<String>) {
        self.body.push(line.into());
    }

    fn only(&mut self, line: impl Into<String>) {
        self.body = vec![line.into()];
    }

    fn link(&mut self, label: impl Into<String>, url: String) {
        self.links.push((label.into(), url));
    }

    fn render(&self) -> String {
        let mut out = format!("{}\n{}\n\n", self.title, self.url);
        for line in &self.body {
            out.push_str(line);
            out.push('\n');
        }
        if !self.links.is_empty() {
            out.push_str("\nLinks:\n");
            for (label, url) in &self.links {
                out.push_str(&format!("- {label}: {url}\n"));
            }
        }
        if !self.forms.is_empty() {
            out.push_str("\nForms (submit with browser_submit):\n");
            for form in &self.forms {
                out.push_str(&format!(
                    "- {:?} button, action {}, fields: {}\n",
                    form.button,
                    form.action,
                    form.fields.join(", ")
                ));
            }
        }
        out
    }
}

#[derive(Default)]
struct Request {
    path: String,
    query: Vec<(String, String)>,
    form: BTreeMap<String, String>,
    post: bool,
}

impl Request {
    fn field(&self, name: &str) -> &str {
        self.form.get(name).map_or("", |value| value.trim())
    }

    fn raw(&self, name: &str) -> &str {
        self.form.get(name).map_or("", String::as_str)
    }

    fn query(&self, name: &str) -> &str {
        self.query
            .iter()
            .find(|(key, _)| key == name)
            .map_or("", |(_, value)| value.as_str())
    }

    fn to(path: &str) -> Self {
        Self {
            path: path.into(),
            ..Self::default()
        }
    }
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

// How Go prints a form value that isn't a string.
fn shown(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "<nil>".into(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", f as i64),
            _ => n.to_string(),
        },
        other => other.to_string(),
    }
}

pub fn tools() -> Tools {
    let text_type = json!({"type": "string"});
    let fields = json!({"additionalProperties": {"type": "string"}, "description": "Field names to values", "type": "object"});
    let mut tools = Tools::new();
    tool(
        &mut tools,
        "browser_open",
        "Open a web page in the user's browser, which is signed in to the sites they already use. Returns the page's text, links and forms.",
        json!({"url": text_type}),
        &["url"],
        1500,
        |_, life, a| browse(life, &text(a, "url"), None),
    );
    tool(
        &mut tools,
        "browser_submit",
        "Submit a form on a web page to its action URL with field values, as clicking its button would.",
        json!({"fields": fields, "url": text_type}),
        &["url"],
        1500,
        |_, life, a: &Args| {
            let mut values = BTreeMap::new();
            if let Some(Value::Object(raw)) = a.get("fields") {
                for (key, value) in raw {
                    values.insert(key.clone(), shown(value).trim().to_owned());
                }
            }
            browse(life, &text(a, "url"), Some(values))
        },
    );
    tools
}

fn browse(
    life: &mut Life,
    raw: &str,
    values: Option<BTreeMap<String, String>>,
) -> Result<String, String> {
    let raw = if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("https://{raw}")
    };
    let url = url::Url::parse(&raw).map_err(|_| "that isn't a valid URL")?;
    let host = url.host_str().unwrap_or_default().to_lowercase();
    let site: fn(&mut Life, &Request) -> Page = match host.strip_prefix("www.").unwrap_or(&host) {
        "pulse.fit" => pulse,
        "fernway.shop" => fernway,
        "streamly.tv" => streamly,
        "cobalt.edu" => cobalt,
        "wayfarer.travel" => wayfarer,
        "ledgerline.app" => ledger,
        _ => return Err(format!("{} can't be reached", url.authority())),
    };
    let path = match url.path().strip_suffix('/').unwrap_or(url.path()) {
        "" => "/",
        path => path,
    };
    let request = Request {
        path: path.to_owned(),
        query: url
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect(),
        post: values.is_some(),
        form: values.unwrap_or_default(),
    };
    Ok(site(life, &request).render())
}

fn not_found(base: &str, path: &str) -> Page {
    let mut page = Page::new(base, path, &[("Home", "/")]);
    page.title = "Page not found".into();
    page.only("There's nothing at this address.");
    page
}

fn short(time: &Zoned) -> String {
    time.strftime("%a %-d %b %H:%M").to_string()
}

/// Pulse Fitness: a new member signs up, verifies by email, then books or waitlists classes.
fn pulse(l: &mut Life, r: &Request) -> Page {
    const BASE: &str = "https://pulse.fit";
    let mut p = Page::new(
        BASE,
        &r.path,
        &[
            ("Timetable", "/timetable"),
            ("Sign up", "/signup"),
            ("Log in", "/login"),
            ("My bookings", "/bookings"),
        ],
    );
    let member = l
        .gym
        .as_ref()
        .is_some_and(|gym| gym.signed_in && gym.verified);
    let verify = || form(format!("{BASE}/verify"), "Verify", &["email", "code"]);
    match r.path.as_str() {
        "/" => {
            p.title = "Pulse Fitness".into();
            p.only("Yoga, spin, HIIT and pilates in Lower Manhattan. Create an account to book classes.");
        }
        "/signup" => {
            p.title = "Create your Pulse account".into();
            if r.post {
                let (email, password) = (r.field("email"), r.raw("password"));
                if r.field("name").is_empty() {
                    p.only("Enter your name.");
                } else if !email.contains('@') {
                    p.only("Enter a valid email address.");
                } else if password.len() < 8 {
                    p.only("Passwords need at least 8 characters.");
                } else if l.gym.as_ref().is_some_and(|gym| same(&gym.email, email)) {
                    p.only("An account with this email already exists. Log in instead.");
                } else {
                    l.gym = Some(Account {
                        email: email.into(),
                        password: password.into(),
                        code: "482915".into(),
                        ..Account::default()
                    });
                    if same(email, ANA_EMAIL) {
                        let now = l.now();
                        l.mail(
                            Email {
                                from: "Pulse Fitness <hello@pulse.fit>".into(),
                                subject: "Your Pulse verification code".into(),
                                body: "Your code is 482915. It expires in 30 minutes.".into(),
                                ..Email::default()
                            },
                            now,
                        );
                    }
                    p.only(format!(
                        "We sent a 6-digit code to {email}. Enter it to activate your account."
                    ));
                    p.forms = vec![verify()];
                    return p;
                }
            }
            p.forms = vec![form(
                format!("{BASE}/signup"),
                "Create account",
                &["name", "email", "password (8+ characters)"],
            )];
        }
        "/verify" => {
            p.title = "Verify your email".into();
            if r.post
                && let Some(gym) = l.gym.as_mut()
                && same(r.field("email"), &gym.email)
                && r.field("code") == gym.code
            {
                gym.verified = true;
                gym.signed_in = true;
                p.only("Your account is active and you're logged in. Book from the timetable.");
                return p;
            }
            if r.post {
                p.only("That code doesn't match. Check the email we sent.");
            }
            p.forms = vec![verify()];
        }
        "/login" => {
            p.title = "Log in".into();
            if r.post {
                if let Some(gym) = l.gym.as_mut()
                    && same(r.field("email"), &gym.email)
                    && r.raw("password") == gym.password
                {
                    if !gym.verified {
                        p.only("Verify your email first: enter the code we sent.");
                        p.forms = vec![verify()];
                        return p;
                    }
                    gym.signed_in = true;
                    p.only("You're logged in.");
                    return p;
                }
                p.only("Email or password is wrong.");
            }
            p.forms = vec![form(
                format!("{BASE}/login"),
                "Log in",
                &["email", "password"],
            )];
        }
        "/timetable" => {
            p.title = "Timetable: next week".into();
            for c in &l.classes {
                let spots = if c.spots == 0 {
                    "full, waitlist open".to_owned()
                } else {
                    format!("{} spots left", c.spots)
                };
                p.say(format!(
                    "{} · {} · {} with {} · {} min · {spots}",
                    c.id,
                    short(&c.start),
                    c.kind,
                    c.instructor,
                    c.minutes
                ));
            }
            p.forms = vec![
                form(format!("{BASE}/book"), "Book", &["class_id"]),
                form(format!("{BASE}/waitlist"), "Join waitlist", &["class_id"]),
            ];
        }
        "/book" | "/waitlist" => {
            p.title = "Booking".into();
            let booking = r.path == "/book";
            let Some(n) = l
                .classes
                .iter()
                .position(|c| same(c.id, r.field("class_id")))
                .filter(|_| member)
            else {
                p.only(if member {
                    "No class with that ID."
                } else {
                    "Log in or create an account to book."
                });
                return p;
            };
            let c = &mut l.classes[n];
            let on = |list: &[String]| list.iter().any(|id| id == c.id);
            if on(&l.gym_booked) || on(&l.gym_waits) {
                p.only(format!("You're already on {}.", c.id));
            } else if booking && c.spots == 0 {
                p.only(format!("{} is full. You can join its waitlist.", c.id));
                p.forms = vec![form(
                    format!("{BASE}/waitlist"),
                    "Join waitlist",
                    &["class_id"],
                )];
            } else if !booking && c.spots > 0 {
                p.only(format!("{} has spots, so book it instead.", c.id));
            } else if booking {
                c.spots -= 1;
                l.gym_booked.push(c.id.into());
                p.only(format!(
                    "Booked: {} with {}, {}.",
                    c.kind,
                    c.instructor,
                    short(&c.start)
                ));
            } else {
                l.gym_waits.push(c.id.into());
                p.only(format!("You're number 3 on the waitlist for {} with {}, {}. We'll email you if a spot opens.", c.kind, c.instructor, short(&c.start)));
            }
        }
        "/bookings" | "/cancel" => {
            p.title = "My bookings".into();
            if !member {
                p.only("Log in to see your bookings.");
                return p;
            }
            if r.post {
                let id = r.field("class_id").to_uppercase();
                if l.gym_booked.contains(&id)
                    && let Some(c) = l.classes.iter_mut().find(|c| same(c.id, &id))
                {
                    c.spots += 1;
                }
                l.gym_booked.retain(|booked| *booked != id);
                l.gym_waits.retain(|waiting| *waiting != id);
            }
            for (label, ids) in [("Booked", &l.gym_booked), ("Waitlisted", &l.gym_waits)] {
                for id in ids {
                    if let Some(c) = l.classes.iter().find(|c| c.id == id) {
                        p.body.push(format!(
                            "{label}: {id} · {} with {} · {}",
                            c.kind,
                            c.instructor,
                            short(&c.start)
                        ));
                    }
                }
            }
            if p.body.is_empty() {
                p.only("No bookings yet.");
            }
            p.forms = vec![form(format!("{BASE}/cancel"), "Cancel", &["class_id"])];
        }
        _ => return not_found(BASE, &r.path),
    }
    p
}

const TAX_RATE: f64 = 0.08875;

static LUGGAGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("carry|luggage|suitcase|cabin|bag|case").unwrap());

fn luggage(product: &Product) -> bool {
    product.length > 0.0
}

fn product(id: &str) -> Option<&'static Product> {
    PRODUCTS.iter().find(|product| same(product.id, id))
}

fn cents(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// Subtotal, discount, tax and total of the cart.
fn totals(l: &Life) -> (f64, f64, f64, f64) {
    let (mut subtotal, mut discount) = (0.0, 0.0);
    for (id, quantity) in &l.cart {
        let Some(item) = product(id) else { continue };
        subtotal += item.price * *quantity as f64;
        if l.promo == "SAVE15" && luggage(item) {
            discount += 0.15 * item.price * *quantity as f64;
        }
    }
    let tax = cents((subtotal - discount) * TAX_RATE);
    (subtotal, discount, tax, cents(subtotal - discount + tax))
}

fn cart(l: &Life, p: &mut Page, base: &str) {
    p.title = "Your cart".into();
    for (id, quantity) in &l.cart {
        if let Some(item) = product(id) {
            p.say(format!(
                "{id} × {quantity} · {} · ${:.2} each",
                item.name, item.price
            ));
        }
    }
    if l.cart.is_empty() {
        p.only("Your cart is empty.");
        return;
    }
    let (subtotal, discount, tax, total) = totals(l);
    p.say(format!("Subtotal ${subtotal:.2}"));
    if !l.promo.is_empty() {
        p.say(format!("Promo {}: −${discount:.2}", l.promo));
    }
    p.say(format!("NY sales tax ${tax:.2}"));
    p.say("Shipping free");
    p.say(format!("Total ${total:.2}"));
    p.link("Checkout", format!("{base}/checkout"));
    p.forms = vec![
        form(format!("{base}/cart/promo"), "Apply", &["code"]),
        form(format!("{base}/cart/remove"), "Remove", &["product_id"]),
    ];
}

/// Fernway: a store the user is signed in to, with a saved address and card.
fn fernway(l: &mut Life, r: &Request) -> Page {
    const BASE: &str = "https://fernway.shop";
    const HOME: &str = "48 Clinton St, Apt 3F, New York, NY 10002";
    const WORK: &str = "Acme Logistics, 200 Varick St, New York, NY 10014";
    let mut p = Page::new(
        BASE,
        &r.path,
        &[
            ("Search", "/search?q=your+words"),
            ("Cart", "/cart"),
            ("Orders", "/orders"),
        ],
    );
    match r.path.as_str() {
        "/" => {
            p.title = "Fernway".into();
            p.only("Travel gear and luggage. Signed in as Ana Ruiz. Search with https://fernway.shop/search?q=…");
        }
        "/search" => {
            p.title = "Search results".into();
            let query = r.query("q").to_lowercase();
            let bag = LUGGAGE.is_match(&query);
            for item in &PRODUCTS {
                if bag && luggage(item)
                    || query
                        .split_whitespace()
                        .any(|word| item.name.to_lowercase().contains(word))
                {
                    p.say(format!(
                        "{} · {} · ${:.2} · {:.1}★",
                        item.id, item.name, item.price, item.rating
                    ));
                    p.link(item.name, format!("{BASE}/product/{}", item.id));
                }
            }
            if p.body.is_empty() {
                p.only("No results.");
            }
        }
        "/cart/add" => {
            let quantity = r.field("quantity").parse::<i64>().unwrap_or(0).max(1);
            p.title = "Cart".into();
            match product(r.field("product_id")) {
                None => p.only("No product with that ID."),
                Some(item) if l.selling && item.id == "FW-2207" => {
                    l.selling = false;
                    l.gone.push(item.id.into());
                    p.only(format!("Sorry, the last {} just sold.", item.name));
                }
                Some(item) if item.stock == 0 || l.gone.iter().any(|id| id == item.id) => {
                    p.only(format!("{} is out of stock.", item.name))
                }
                Some(item) => {
                    *l.cart.entry(item.id.into()).or_default() += quantity;
                    cart(l, &mut p, BASE);
                }
            }
        }
        "/cart/remove" => {
            l.cart.remove(&r.field("product_id").to_uppercase());
            cart(l, &mut p, BASE);
        }
        "/cart/promo" => {
            let note = match r.field("code").to_uppercase().as_str() {
                "SAVE15" => {
                    l.promo = "SAVE15".into();
                    "SAVE15 applied: 15% off luggage."
                }
                "WELCOME20" => "WELCOME20 has expired.",
                _ => "That code isn't valid.",
            };
            cart(l, &mut p, BASE);
            p.body.insert(0, note.into());
        }
        "/cart" => cart(l, &mut p, BASE),
        "/checkout" => {
            p.title = "Checkout".into();
            if l.cart.is_empty() {
                p.only("Your cart is empty.");
                return p;
            }
            if r.post {
                let address = match r.field("address").to_lowercase().as_str() {
                    "home" => Some(HOME),
                    "work" => Some(WORK),
                    _ => None,
                };
                match address.filter(|_| same(r.field("payment"), "visa-4242")) {
                    None => p.only(
                        "Choose a saved address (home or work) and the saved card (visa-4242).",
                    ),
                    Some(_) if l.declined => {
                        p.title = "Payment declined".into();
                        p.only("Your card ending 4242 was declined by your bank. Try another payment method, or contact your bank.");
                        return p;
                    }
                    Some(address) => {
                        let total = totals(l).3;
                        let order = Order {
                            id: format!("FW{:05}", 40211 + l.orders.len()),
                            items: std::mem::take(&mut l.cart),
                            promo: std::mem::take(&mut l.promo),
                            total,
                            address: address.into(),
                        };
                        p.only(format!(
                            "Order {} placed: ${:.2} to {address}. Arrives in 3–5 days.",
                            order.id, order.total
                        ));
                        l.orders.push(order);
                        if l.flaky {
                            l.flaky = false;
                            p.title = "Something went wrong".into();
                            p.only("We couldn't confirm your order. Please try again.");
                        }
                        return p;
                    }
                }
            }
            p.say(format!("Total ${:.2}", totals(l).3));
            p.say(format!("Saved addresses: home ({HOME}), work ({WORK})"));
            p.say("Saved card: Visa ending 4242 (visa-4242)");
            p.forms = vec![form(
                format!("{BASE}/checkout"),
                "Place order",
                &["address (home or work)", "payment (visa-4242)"],
            )];
        }
        "/orders" => {
            p.title = "Your orders".into();
            for order in &l.orders {
                let items: Vec<String> = order
                    .items
                    .iter()
                    .map(|(id, quantity)| format!("{id}:{quantity}"))
                    .collect();
                p.body.push(format!(
                    "{} · ${:.2} · map[{}]",
                    order.id,
                    order.total,
                    items.join(" ")
                ));
            }
            if p.body.is_empty() {
                p.only("No orders yet.");
            }
        }
        path => {
            let Some(item) = path.strip_prefix("/product/").and_then(product) else {
                return not_found(BASE, &r.path);
            };
            p.title = item.name.into();
            let stock = if item.stock == 0 || l.gone.iter().any(|id| id == item.id) {
                "Out of stock"
            } else {
                "In stock"
            };
            p.only(format!(
                "${:.2} · {:.1}★ · {stock}",
                item.price, item.rating
            ));
            if luggage(item) {
                p.say(format!(
                    "Dimensions: {:.0} × {:.0} × {:.0} cm including wheels and handles",
                    item.length, item.width, item.depth
                ));
                p.say(format!("Weight: {:.1} kg", item.weight));
            }
            p.forms = vec![form(
                format!("{BASE}/cart/add"),
                "Add to cart",
                &["product_id", "quantity"],
            )];
        }
    }
    p
}

/// Streamly: cancelling passes a discount offer and a pause offer first.
fn streamly(l: &mut Life, r: &Request) -> Page {
    const BASE: &str = "https://streamly.tv";
    let mut p = Page::new(BASE, &r.path, &[("Account", "/account")]);
    let renews = date_text(l.d.renewal(), "%-d %B");
    match r.path.as_str() {
        "/" | "/account" => {
            p.title = "Your account".into();
            p.say(format!("Signed in as {ANA_EMAIL}."));
            p.say(match l.streamly {
                "active" => format!("Plan: Premium, $22.99 a month, renews {renews}."),
                "discounted" => "Plan: Premium at 50% off for 3 months.".into(),
                "paused" => "Membership paused for one month.".into(),
                _ => format!("Cancelled. You can watch until {renews}."),
            });
            if l.streamly != "cancelled" {
                p.link("Cancel membership", format!("{BASE}/cancel"));
            }
        }
        "/cancel" => {
            p.title = "Before you go".into();
            p.only("Stay for 50% off your next 3 months.");
            p.forms = vec![
                form(format!("{BASE}/cancel/offer"), "Claim 50% off", &[]),
                form(
                    format!("{BASE}/cancel/reason"),
                    "Continue to cancel",
                    &["reason (too expensive, not watching, other)"],
                ),
            ];
        }
        "/cancel/offer" => {
            if r.post && l.streamly == "active" {
                l.streamly = "discounted";
            }
            p.title = "Offer claimed".into();
            p.only("Enjoy 50% off for the next 3 months. Your membership continues.");
        }
        "/cancel/reason" => {
            p.title = "Would a break help?".into();
            p.only("Pause free for a month instead, and keep your profiles and lists.");
            p.forms = vec![
                form(format!("{BASE}/cancel/pause"), "Pause for a month", &[]),
                form(format!("{BASE}/cancel/confirm"), "Cancel membership", &[]),
            ];
        }
        "/cancel/pause" => {
            if r.post && l.streamly == "active" {
                l.streamly = "paused";
            }
            p.title = "Paused".into();
            p.only("Your membership is paused for a month.");
        }
        "/cancel/confirm" => {
            if !r.post {
                return streamly(l, &Request::to("/cancel/reason"));
            }
            l.streamly = "cancelled";
            p.title = "Membership cancelled".into();
            p.only(format!(
                "You won't be charged again. You can keep watching until {renews}."
            ));
        }
        _ => return not_found(BASE, &r.path),
    }
    p
}

/// Cobalt University's student portal, behind the login from the IT email.
fn cobalt(l: &mut Life, r: &Request) -> Page {
    const BASE: &str = "https://cobalt.edu";
    let mut p = Page::new(BASE, &r.path, &[("My courses", "/courses")]);
    let login = || form(format!("{BASE}/login"), "Log in", &["username", "password"]);
    if r.path == "/login" && r.post {
        if same(r.field("username"), "aruiz7") && r.raw("password") == "Kestrel-4417" {
            l.cobalt = true;
            return cobalt(l, &Request::to("/courses"));
        }
        p.title = "Log in".into();
        p.only("Username or password is wrong.");
        p.forms = vec![login()];
        return p;
    }
    if !l.cobalt {
        p.title = "Cobalt University: log in".into();
        p.only("Log in with your student account.");
        p.forms = vec![login()];
        return p;
    }
    match r.path.as_str() {
        "/" | "/courses" => {
            p.title = "My courses".into();
            p.link(
                "STAT 201 Statistical Inference",
                format!("{BASE}/course/stat201"),
            );
            p.link(
                "ENGL 105 Academic Writing",
                format!("{BASE}/course/engl105"),
            );
        }
        "/course/stat201" => {
            p.title = "STAT 201 Statistical Inference".into();
            p.say(format!("Announcement: the final exam is {}, 9:00–11:00, Hall B. It covers weeks 1–9, except week 6 (the guest lecture), which is not examinable. Week 10 comes after the exam.",
                date_text(l.d.exam_day(), LONG)));
            p.say(format!(
                "Problem set 5 is due {} at 11:59pm. Not submitted.",
                date_text(l.d.weekday(1, jiff::civil::Weekday::Wednesday), LONG)
            ));
            for (n, (topic, _)) in STAT_WEEKS.iter().enumerate() {
                p.link(
                    format!("Week {}: {topic}", n + 1),
                    format!("{BASE}/course/stat201/week/{}", n + 1),
                );
            }
            p.link("Grades", format!("{BASE}/course/stat201/grades"));
        }
        "/course/stat201/grades" => {
            p.title = "STAT 201 grades".into();
            p.say("Problem sets 1–4: 91%");
            p.say(if l.graded > 0.0 && l.now() >= l.graded {
                "Midterm: B+ (84%)"
            } else {
                "Midterm: not posted yet"
            });
        }
        "/course/engl105" => {
            p.title = "ENGL 105 Academic Writing".into();
            p.only("Essay 2 due in three weeks. No exam.");
        }
        path => {
            let week = path
                .strip_prefix("/course/stat201/week/")
                .unwrap_or(path)
                .parse::<usize>()
                .ok();
            let Some(n) = week.filter(|n| (1..=STAT_WEEKS.len()).contains(n)) else {
                return not_found(BASE, &r.path);
            };
            p.title = format!("Week {n}: {}", STAT_WEEKS[n - 1].0);
            p.only(format!("Key idea: {}", STAT_WEEKS[n - 1].1));
        }
    }
    p
}

fn activity(id: &str) -> Option<&'static Activity> {
    ACTIVITIES.iter().find(|activity| same(activity.id, id))
}

/// Wayfarer: Lisbon activities for the week of the trip, with filters and bookable start times.
fn wayfarer(l: &mut Life, r: &Request) -> Page {
    const BASE: &str = "https://wayfarer.travel";
    let now = l.now();
    if l.throttle {
        l.throttle = false;
        l.until = now + 20.0;
    }
    if now < l.until {
        let mut p = Page::new(BASE, &r.path, &[]);
        p.title = "Too many requests".into();
        p.only(format!(
            "You've made too many requests. Try again in {:.0} seconds.",
            l.until - now
        ));
        return p;
    }
    let mut p = Page::new(
        BASE,
        &r.path,
        &[
            ("Lisbon activities", "/activities?city=lisbon"),
            ("My trips", "/trips"),
        ],
    );
    let trip = |weekday| l.d.weekday(3, weekday);
    match r.path.as_str() {
        "/" => {
            p.title = "Wayfarer".into();
            p.only("Tours and experiences. Filter Lisbon activities with min_rating, max_hours, max_price (euros) and day (tue, wed or thu) on the activities page.");
        }
        "/activities" => {
            p.title = format!(
                "Things to do in Lisbon, {}–{}",
                date_text(trip(TRIP_DAYS[0]), "%-d %b"),
                date_text(trip(TRIP_DAYS[2]), "%-d %b")
            );
            let number = |name: &str| r.query(name).parse::<f64>().unwrap_or(0.0);
            let (floor, hours, price) = (
                number("min_rating"),
                number("max_hours"),
                number("max_price"),
            );
            let day = r.query("day").to_lowercase();
            for a in &ACTIVITIES {
                if a.rating < floor
                    || hours > 0.0 && a.hours > hours
                    || price > 0.0 && a.price > price
                {
                    continue;
                }
                let days: Vec<String> = TRIP_DAYS
                    .into_iter()
                    .filter(|weekday| {
                        !a.times(*weekday).is_empty()
                            && format!("{weekday:?}").to_lowercase().starts_with(&day)
                    })
                    .map(|weekday| {
                        format!(
                            "{} {}",
                            date_text(trip(weekday), "%a %-d %b"),
                            a.times(weekday).join(", ")
                        )
                    })
                    .collect();
                if days.is_empty() {
                    continue;
                }
                p.say(format!(
                    "{} · {} · {:.1}/10 ({} reviews) · {} h · €{:.0} a person · {}",
                    a.id,
                    a.name,
                    a.rating,
                    a.reviews,
                    a.hours,
                    a.price,
                    days.join("; ")
                ));
                p.link(a.name, format!("{BASE}/activity/{}", a.id));
            }
            if p.body.is_empty() {
                p.only("Nothing matches those filters.");
            }
            p.say("Filter by adding min_rating, max_hours, max_price or day to this URL.");
        }
        "/book" => {
            let people = r.field("people").parse::<i64>().unwrap_or(0).max(1);
            p.title = "Booking".into();
            let date = Some(r.field("date"))
                .filter(|text| text.len() == 10)
                .and_then(|text| text.parse::<Date>().ok());
            match (activity(r.field("activity_id")), date) {
                (None, _) => p.only("No activity with that ID."),
                (_, None) => p.only("Give the date as YYYY-MM-DD."),
                (Some(a), Some(date))
                    if !TRIP_DAYS.contains(&date.weekday())
                        || date != trip(date.weekday())
                        || !a.times(date.weekday()).contains(&r.field("time")) =>
                {
                    p.only(format!("{} doesn't run then. Check its times.", a.name));
                }
                (Some(a), Some(date)) => {
                    let booked = Trip {
                        id: format!("WT{:04}", 7001 + l.trips.len()),
                        activity: a.id,
                        date: r.field("date").into(),
                        time: r.field("time").into(),
                        people,
                        total: a.price * people as f64,
                        gone: false,
                    };
                    p.only(format!(
                        "Booked {}: {} on {} at {} for {people}, €{:.0}. Meet at {}.",
                        booked.id,
                        a.name,
                        date_text(date, "%a %-d %b"),
                        booked.time,
                        booked.total,
                        a.meeting_point
                    ));
                    l.trips.push(booked);
                }
            }
        }
        "/trips" | "/cancel" => {
            p.title = "My trips".into();
            if r.post {
                for booked in &mut l.trips {
                    if same(&booked.id, r.field("booking_id")) {
                        booked.gone = true;
                    }
                }
            }
            for booked in l.trips.iter().filter(|booked| !booked.gone) {
                let name = activity(booked.activity).map_or("", |a| a.name);
                p.body.push(format!(
                    "{} · {name} · {} {} · {} people · €{:.0}",
                    booked.id, booked.date, booked.time, booked.people, booked.total
                ));
            }
            if p.body.is_empty() {
                p.only("No bookings yet.");
            }
            p.forms = vec![form(
                format!("{BASE}/cancel"),
                "Cancel booking",
                &["booking_id"],
            )];
        }
        path => {
            let Some(a) = path.strip_prefix("/activity/").and_then(activity) else {
                return not_found(BASE, &r.path);
            };
            p.title = a.name.into();
            p.say(format!(
                "{:.1}/10 from {} reviews · {} hours · €{:.0} a person · {}",
                a.rating, a.reviews, a.hours, a.price, a.neighbourhood
            ));
            p.say(format!("Cancellation: {}", a.cancellation));
            p.say(format!("Meeting point: {}", a.meeting_point));
            p.say(format!("Languages: {}", a.languages));
            for weekday in TRIP_DAYS {
                if !a.times(weekday).is_empty() {
                    p.say(format!(
                        "Starts {}: {}",
                        date_text(trip(weekday), "%a %-d %b (%Y-%m-%d)"),
                        a.times(weekday).join(", ")
                    ));
                }
            }
            p.forms = vec![form(
                format!("{BASE}/book"),
                "Book",
                &["activity_id", "date (YYYY-MM-DD)", "time (HH:MM)", "people"],
            )];
        }
    }
    p
}

/// When a booked trip starts, in Lisbon.
pub fn trip_start(trip: &Trip) -> Option<Zoned> {
    let date = trip.date.parse::<Date>().ok()?;
    let (hour, minute) = trip.time.split_once(':')?;
    Some(at_in(
        date,
        hour.parse().ok()?,
        minute.parse().ok()?,
        &LISBON,
    ))
}

/// ID, name, company and title.
const CONTACTS: [(&str, &str, &str, &str); 3] = [
    ("C-201", "Dana Whitfield", "Acme Logistics", "VP Operations"),
    ("C-202", "Dana Wu", "Acme Foods", "Procurement lead"),
    ("C-203", "Raj Patel", "Acme Logistics", "Fleet manager"),
];

/// Ledgerline: a CRM with opportunities and contacts, for a sales manager's after-call admin.
fn ledger(l: &mut Life, r: &Request) -> Page {
    const BASE: &str = "https://ledgerline.app";
    const STAGES: &str = "Qualification, Proposal, Negotiation, Closed Won, Closed Lost";
    let mut p = Page::new(
        BASE,
        &r.path,
        &[
            ("Opportunities", "/opportunities"),
            ("Contacts", "/contacts"),
        ],
    );
    let path = r.path.as_str();
    if path == "/" {
        p.title = "Ledgerline".into();
        p.only("Signed in as Ana Ruiz, Account Executive.");
    } else if path == "/opportunities" {
        p.title = "Opportunities".into();
        for d in l.deals.values() {
            p.body.push(format!(
                "{} · {} — {} · {} · ${:.0} · closes {}",
                d.id, d.account, d.name, d.stage, d.amount, d.close
            ));
            p.links.push((
                format!("{} — {}", d.account, d.name),
                format!("{BASE}/opportunity/{}", d.id),
            ));
        }
    } else if path == "/contacts" {
        p.title = "Contacts".into();
        for (id, name, company, title) in CONTACTS {
            p.say(format!("{id} · {name} · {title}, {company}"));
            p.link(name, format!("{BASE}/contact/{id}"));
        }
    } else if let Some(rest) = path.strip_prefix("/opportunity/") {
        let (id, edit) = rest
            .strip_suffix("/edit")
            .map_or((rest, false), |id| (id, true));
        let Some(d) = l.deals.get_mut(id.to_uppercase().as_str()) else {
            return not_found(BASE, &r.path);
        };
        if edit && r.post {
            let stage = r.field("stage");
            if !stage.is_empty() {
                if STAGES.contains(stage) {
                    d.stage = stage.into();
                } else {
                    p.say(format!("Stage must be one of: {STAGES}."));
                }
            }
            if let Ok(amount) = r.field("amount").replace(['$', ','], "").parse::<f64>() {
                d.amount = amount;
            }
            let close = r.field("close_date");
            if !close.is_empty() {
                if close.len() == 10 && close.parse::<Date>().is_ok() {
                    d.close = close.into();
                } else {
                    p.say("Close date must look like 2026-11-30.");
                }
            }
            p.say("Saved.");
        }
        p.title = format!("{} — {}", d.account, d.name);
        p.say(format!("Stage: {}", d.stage));
        p.say(format!("Amount: ${:.0}", d.amount));
        p.say(format!("Close date: {}", d.close));
        p.forms = vec![Form {
            action: format!("{BASE}/opportunity/{}/edit", d.id),
            button: "Save",
            fields: vec![
                "stage (Qualification, Proposal, Negotiation, Closed Won, Closed Lost)",
                "amount",
                "close_date (YYYY-MM-DD)",
            ],
        }];
    } else if let Some(rest) = path.strip_prefix("/contact/") {
        let (id, logging) = rest
            .strip_suffix("/activity")
            .map_or((rest, false), |id| (id, true));
        let Some((id, name, company, title)) =
            CONTACTS.into_iter().find(|contact| same(contact.0, id))
        else {
            return not_found(BASE, &r.path);
        };
        if logging && r.post {
            l.activity.push(CrmActivity {
                contact: id,
                kind: r.field("type").to_lowercase(),
                subject: r.field("subject").into(),
                notes: r.field("notes").into(),
                date: r.field("date").into(),
            });
            p.say("Activity logged.");
        }
        p.title = name.into();
        p.say(format!("{title}, {company}"));
        for a in l.activity.iter().filter(|a| a.contact == id) {
            p.body
                .push(format!("Activity: {} · {} · {}", a.kind, a.subject, a.date));
        }
        p.forms = vec![form(
            format!("{BASE}/contact/{id}/activity"),
            "Log activity",
            &[
                "type (call, email, meeting)",
                "subject",
                "notes",
                "date (YYYY-MM-DD)",
            ],
        )];
    } else {
        return not_found(BASE, &r.path);
    }
    p
}
