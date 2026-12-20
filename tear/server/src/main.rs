//! Tear host for server-level Polymux models. `tear/run.sh` builds the server and runs this.

mod chats;
mod harness;

fn main() {
    if let Err(err) = tear_host::serve_tests(vec![Box::new(chats::ChatsTest)]) {
        eprintln!("polymux-tear: {err}");
        std::process::exit(1);
    }
}
