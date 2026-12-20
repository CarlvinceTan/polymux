use std::io::Read;

fn main() {
    let mut s = String::new();
    std::io::stdin().read_to_string(&mut s).unwrap();
    let lines: Vec<String> = serde_json::from_str(&s).unwrap();
    let out: Vec<serde_json::Value> = lines
        .iter()
        .map(|l| {
            let c = permissions::shell::commands(l);
            serde_json::json!({"texts": c.texts, "aliases": c.aliases, "opaque": c.opaque})
        })
        .collect();
    println!("{}", serde_json::to_string(&out).unwrap());
}
