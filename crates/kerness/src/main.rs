//! The `kerness` command. All of it is in the library, where the Python package
//! finds it as well.

fn main() {
    std::process::exit(kerness::cli::main(std::env::args_os().skip(1)));
}
