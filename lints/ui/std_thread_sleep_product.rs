// edition:2024
// Without `--test` there is no test code: nothing is reported.
use std::time::Duration;

fn product() {
    std::thread::sleep(Duration::from_millis(1));
}

#[cfg(test)]
mod tests {
    #[test]
    fn not_compiled() {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

fn main() {
    product();
}
