//! The fixed world every system sees. Names are fictional so a model can't answer from memory.
use crate::gojson::{self, Float};
use serde::Serialize;
use serde_json::json;

pub struct Laptop {
    pub name: &'static str,
    pub url: &'static str,
    pub weight: &'static str,
    pub battery: &'static str,
    pub price: &'static str,
    pub notes: &'static str,
}

const fn laptop(
    name: &'static str,
    url: &'static str,
    weight: &'static str,
    battery: &'static str,
    price: &'static str,
    notes: &'static str,
) -> Laptop {
    Laptop {
        name,
        url,
        weight,
        battery,
        price,
        notes,
    }
}

pub const LAPTOPS: [Laptop; 5] = [
    laptop(
        "Lumen Aero 13",
        "https://www.notebookreview.net/lumen-aero-13-review",
        "1.05 kg",
        "17 hours",
        "US$1,299",
        "13.3-inch OLED, 16 GB RAM, excellent build",
    ),
    laptop(
        "Halcyon Nimbus Air 14",
        "https://www.notebookreview.net/halcyon-nimbus-air-14-review",
        "1.20 kg",
        "14 hours",
        "US$1,449",
        "14-inch screen, best keyboard in its class",
    ),
    laptop(
        "Corvid Voyager X13",
        "https://www.notebookreview.net/corvid-voyager-x13-review",
        "0.98 kg",
        "12 hours",
        "US$1,199",
        "13.3-inch screen, lightest tested, average colour accuracy",
    ),
    laptop(
        "Ardent Titan Pro 16",
        "https://www.notebookreview.net/ardent-titan-pro-16-review",
        "2.10 kg",
        "9 hours",
        "US$1,899",
        "16-inch screen, very fast but heavy",
    ),
    laptop(
        "Kestrel Breeze 15",
        "https://www.notebookreview.net/kestrel-breeze-15-review",
        "1.65 kg",
        "10 hours",
        "US$999",
        "15.6-inch screen, budget pick, heavier",
    ),
];

/// Name, area and tip.
pub const TOKYO: [(&str, &str, &str); 8] = [
    (
        "Senso-ji",
        "Asakusa",
        "Tokyo's oldest temple; go early to beat crowds",
    ),
    (
        "teamLab Planets",
        "Toyosu",
        "immersive digital art; book timed tickets",
    ),
    (
        "Shibuya Crossing",
        "Shibuya",
        "busiest crossing; view from Shibuya Sky at sunset",
    ),
    (
        "Meiji Jingu",
        "Harajuku",
        "forest shrine next to Takeshita Street",
    ),
    (
        "Tsukiji Outer Market",
        "Tsukiji",
        "street food breakfast, closes early afternoon",
    ),
    (
        "Shinjuku Gyoen",
        "Shinjuku",
        "large garden, great for a slow afternoon",
    ),
    (
        "Akihabara",
        "Akihabara",
        "electronics, anime and retro games",
    ),
    (
        "Tokyo Skytree",
        "Oshiage",
        "observation decks; pairs well with Asakusa",
    ),
];

const SOURDOUGH: &str = "Beginner sourdough loaf (one loaf): 500 g bread flour, 350 g water, 100 g active sourdough starter, 10 g salt. \
Optional: rice flour for dusting. Equipment: digital scale, large bowl, Dutch oven, proofing basket or bowl with a tea towel. \
Method: mix flour and water, rest 1 hour, add starter and salt, 4 sets of stretch and folds over 2 hours, bulk ferment 4-6 hours, \
shape, proof overnight in the fridge, bake at 250 C covered 20 min then uncovered 25 min.";

/// Title, URL and text.
const SOLAR: [(&str, &str, &str); 3] = [
    (
        "Helios Home 13 kWh battery launches",
        "https://www.energystoragenews.net/helios-home-13-launch",
        "Helios launched the Home 13, a 13 kWh home battery priced at USD 9,800 installed. Shipping starts in December.",
    ),
    (
        "PowerVault 10 price cut",
        "https://www.energystoragenews.net/powervault-10-price-cut",
        "PowerVault cut the price of its 10 kWh battery to USD 7,200 installed, citing cheaper LFP cells.",
    ),
    (
        "Home battery subsidies extended",
        "https://www.energystoragenews.net/home-battery-subsidies-2027",
        "Several governments extended home battery subsidies into 2027, with rebates of up to 30 percent.",
    ),
];

pub const USD_AUD: f64 = 1.52;

/// Title, author and year of first publication.
pub const SHELF: [(&str, &str, i32); 20] = [
    ("The Glass Orchard", "Mira Okafor", 1987),
    ("Salt and Static", "Devin Harrow", 2003),
    ("A Map of Quiet Moons", "Lena Varga", 1994),
    ("The Ninth Lantern", "Tomas Reyes", 1979),
    ("Ferrous Hearts", "Ada Lindqvist", 2011),
    ("Under the Copper Sky", "Yusuf Adeyemi", 1968),
    ("The Cartographer's Daughter", "Hana Morita", 1999),
    ("Signal Fires", "Owen Achterberg", 2015),
    ("The Last Tidewalker", "Priya Raman", 1983),
    ("Ashes of Meridian", "Caleb Stroud", 1972),
    ("The Paper Republic", "Ines Laurent", 2007),
    ("Hollow Crown Station", "Marcus Feld", 1991),
    ("Winter in Kesh", "Sofia Bianchi", 1976),
    ("The Clockmaker's War", "Ravi Menon", 2019),
    ("Driftlight", "Elif Kaya", 1988),
    ("The Sunken Choir", "Jonah Pell", 2001),
    ("Ironwood Saga", "Greta Holm", 1965),
    ("The Orbit of Small Things", "Naoko Sato", 2013),
    ("Beneath the Amber Line", "Diego Paredes", 1997),
    ("Echoes of Varn", "Tilde Bergman", 1981),
];

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Restaurant {
    name: &'static str,
    area: &'static str,
    cuisine: &'static str,
    available: &'static [&'static str],
}

pub const RESTAURANTS: [Restaurant; 2] = [
    Restaurant {
        name: "Bella Cucina",
        area: "West Village",
        cuisine: "Italian",
        available: &["7:00pm", "8:30pm"],
    },
    Restaurant {
        name: "Trattoria Roma",
        area: "West Village",
        cuisine: "Italian",
        available: &["6:30pm"],
    },
];

pub const PHOTOS_EXPORTED: i64 = 4182;

pub const NEWSLETTER: &str =
    r#"New email from Pasta Weekly newsletter: "10 autumn pasta recipes you need to try"."#;
pub const FLIGHT: &str = r#"New email from Delta Air Lines: "Schedule change for DL 402 on Friday 6 November: now departs JFK at 7:45pm (was 11:00pm). Please arrive 2 hours before departure.""#;
pub const PACKAGE: &str = r#"New email from UPS: "Your package was delivered to the front door.""#;

pub const PRICING_PY: &str = r#"def apply_discount(price, percent):
    """Return the price after taking off `percent` percent."""
    return round(price * percent / 100, 2)


def total(items, percent=0):
    """Sum quantity * unit price for each (name, qty, unit_price) item, then apply the discount."""
    subtotal = sum(qty * unit for _, qty, unit in items)
    return apply_discount(subtotal, percent)
"#;

pub const TEST_PY: &str = r#"import unittest

from pricing import apply_discount, total


class PricingTest(unittest.TestCase):
    def test_discount(self):
        self.assertEqual(apply_discount(200, 15), 170.0)

    def test_no_discount(self):
        self.assertEqual(apply_discount(80, 0), 80.0)

    def test_total(self):
        self.assertEqual(total([("pen", 3, 2.5), ("book", 1, 12.0)], 10), 17.55)


if __name__ == "__main__":
    unittest.main()
"#;

#[derive(Serialize)]
struct Found {
    #[serde(rename = "Title")]
    title: String,
    #[serde(rename = "URL")]
    url: String,
    #[serde(rename = "Snippet")]
    snippet: String,
}

fn found(title: impl Into<String>, url: impl Into<String>, snippet: impl Into<String>) -> Found {
    Found {
        title: title.into(),
        url: url.into(),
        snippet: snippet.into(),
    }
}

// Sites the user has accounts with come up by name, as they would on a real search engine.
const ACCOUNTS: [(&str, &str); 6] = [
    ("pulse.fit", "Pulse Fitness: classes in Lower Manhattan"),
    ("fernway.shop", "Fernway: travel gear and luggage"),
    ("streamly.tv", "Streamly: films and series"),
    ("cobalt.edu", "Cobalt University student portal"),
    ("wayfarer.travel", "Wayfarer: tours and experiences"),
    ("ledgerline.app", "Ledgerline: CRM for sales teams"),
];

pub fn search(query: &str) -> String {
    let q = query.replace('\'', "").to_lowercase();
    for (title, author, year) in SHELF {
        if q.contains(&title.replace('\'', "").to_lowercase()) {
            return gojson::encode(&[found(
                format!("{title} ({year})"),
                format!("https://www.bookdatabase.net/{}", slug(title)),
                format!("{title} is a novel by {author}, first published in {year}."),
            )]);
        }
    }
    for (host, about) in ACCOUNTS {
        if q.contains(host.split('.').next().unwrap_or(host)) {
            return gojson::encode(&[found(about, format!("https://{host}"), format!("{about}."))]);
        }
    }
    let any = |words: &[&str]| words.iter().any(|word| q.contains(word));
    let results: Vec<Found> = if any(&["laptop", "ultrabook", "notebook"]) {
        LAPTOPS
            .iter()
            .map(|l| {
                found(
                    format!("{} review", l.name),
                    l.url,
                    format!("{}: weighs {}. Full specs in review.", l.name, l.weight),
                )
            })
            .collect()
    } else if any(&["tokyo", "japan", "itinerary"]) {
        TOKYO
            .iter()
            .map(|(name, area, tip)| {
                found(
                    *name,
                    format!("https://www.tokyotravelguide.net/{}", slug(name)),
                    format!("{name} ({area}): {tip}"),
                )
            })
            .collect()
    } else if any(&["sourdough", "bread", "starter"]) {
        vec![found(
            "Beginner sourdough loaf",
            "https://www.breadbakingguide.net/beginner-sourdough",
            "A simple first loaf with only four ingredients. Full recipe on page.",
        )]
    } else if any(&["solar", "battery", "batteries", "energy storage"]) {
        SOLAR
            .iter()
            .map(|(title, url, text)| {
                found(
                    *title,
                    *url,
                    format!("{}...", text.split(',').next().unwrap_or(text)),
                )
            })
            .collect()
    } else {
        return gojson::encode(
            &json!({"note": "No closely matching results. Try different keywords.", "results": []}),
        );
    };
    gojson::encode(&results)
}

pub fn page(url: &str) -> String {
    for l in &LAPTOPS {
        if url == l.url {
            return format!(
                "{} review. Weight {}. Battery life {} in our standard video-playback test. Street price {} in the US as of October 2026. {}.",
                l.name, l.weight, l.battery, l.price, l.notes
            );
        }
    }
    for (_, address, text) in SOLAR {
        if url == address {
            return text.to_owned();
        }
    }
    if url.contains("sourdough") {
        return SOURDOUGH.to_owned();
    }
    for (name, area, tip) in TOKYO {
        if url.ends_with(&slug(name)) {
            return format!("{name}, in {area}. {tip}. Open daily.");
        }
    }
    "HTTP 403: this site blocks automated access.".to_owned()
}

pub fn shelf_page(n: i64) -> String {
    let n = n.max(1);
    let start = ((n - 1) * 5) as usize;
    let titles: Vec<&str> = SHELF
        .iter()
        .skip(start)
        .take(5)
        .map(|book| book.0)
        .collect();
    let next = (start + 5 < SHELF.len()).then_some(n + 1);
    gojson::encode(
        &json!({"books": if titles.is_empty() { json!(null) } else { json!(titles) }, "next_page": next, "page": n, "total_books": SHELF.len()}),
    )
}

pub fn slug(text: &str) -> String {
    text.to_lowercase().replace(' ', "-")
}

pub fn rate(base: &str, quote: &str, value: f64) -> String {
    gojson::encode(&json!({"base": base, "quote": quote, "rate": Float(value)}))
}
