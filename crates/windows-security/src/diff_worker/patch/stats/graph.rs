//! Git's default non-terminal diffstat uses 79 display cells. A single
//! set of column widths applies to all rows, so retain bounded labels and
//! counts, never file contents or a rendered patch.
use super::{Counts, Patch, Write, io};

const MAX_ROWS: usize = 32_768;
const WIDTH: usize = 79;

struct Row {
    path: String,
    value: Value,
}
enum Value {
    Text(Counts),
    Binary(Option<(usize, usize)>),
}

#[derive(Default)]
pub(super) struct Graph {
    rows: Vec<Row>,
    label_bytes: usize,
    names: usize,
    numbers: usize,
    longest: usize,
    binary: usize,
}

fn digits(number: usize) -> usize {
    1 + number.checked_ilog10().unwrap_or_default() as usize
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "unsupported git diff --stat layout, use --numstat for the complete paths and counts",
    )
}

impl Graph {
    pub(super) fn push(
        &mut self,
        path: String,
        counts: Option<Counts>,
        sizes: Option<(usize, usize)>,
    ) -> io::Result<()> {
        // Git normally quotes non-ASCII names. With core.quotePath=false
        // these would require Git's exact Unicode terminal width tables.
        if !path.is_ascii() || path.bytes().any(|b| b.is_ascii_control()) {
            return Err(unsupported());
        }
        super::add(&mut self.label_bytes, path.len())?;
        if self.rows.len() >= MAX_ROWS || self.label_bytes > super::super::MAX_OUTPUT {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.names = self.names.max(path.len());
        let value = match counts {
            Some(counts) => {
                let changed = counts
                    .added
                    .checked_add(counts.deleted)
                    .ok_or_else(unsupported)?;
                self.longest = self.longest.max(changed);
                self.numbers = self.numbers.max(digits(changed));
                Value::Text(counts)
            }
            None => {
                self.numbers = self.numbers.max("Bin".len());
                let (from, to) = sizes.unwrap_or_default();
                let bytes = digits(from) + digits(to) + " ->  bytes".len();
                self.binary = self.binary.max(bytes);
                Value::Binary(sizes.filter(|pair| *pair != (0, 0)))
            }
        };
        self.rows.push(Row { path, value });
        Ok(())
    }

    pub(super) fn write_to(self, out: &mut Patch) -> io::Result<()> {
        let Graph {
            rows,
            names,
            numbers,
            longest,
            binary,
            ..
        } = self;
        // Reserve the leading blank, the separator and the space after
        // the number. Spend spare graph columns on the path before cutting it.
        let available = WIDTH - 5 - numbers;
        let names = names.min(50.max(available.saturating_sub(longest.max(binary))));
        let width = available - names;
        for Row { path, value } in rows {
            if path.len() > names {
                let tail = names - 3;
                let suffix = &path[path.len() - tail..];
                let shown = suffix.find('/').map_or(suffix, |i| &suffix[i..]);
                write!(out, " ...{shown:<tail$} | ")?;
            } else {
                write!(out, " {path:<names$} | ")?;
            }
            match value {
                Value::Binary(sizes) => {
                    write!(out, "{:>numbers$}", "Bin")?;
                    if let Some((from, to)) = sizes {
                        write!(out, " {from} -> {to} bytes")?;
                    }
                }
                Value::Text(counts) => {
                    let total = counts.added + counts.deleted;
                    write!(out, "{total:>numbers$}")?;
                    if total > 0 {
                        let (plus, minus) = bars(counts, longest, width)?;
                        write!(out, " {}{}", "+".repeat(plus), "-".repeat(minus))?;
                    }
                }
            }
            writeln!(out)?;
        }
        Ok(())
    }
}

// Round the total and the smaller segment first. Keep at least one
// character for each nonempty side even at the largest scale.
fn bars(
    Counts { added, deleted }: Counts,
    longest: usize,
    width: usize,
) -> io::Result<(usize, usize)> {
    if longest <= width {
        return Ok((added, deleted));
    }
    let scaled = |n: usize| -> io::Result<usize> {
        if n == 0 {
            return Ok(0);
        }
        Ok(1 + n.checked_mul(width - 1).ok_or_else(unsupported)? / longest)
    };
    let size = scaled(added + deleted)?.max(usize::from(added > 0) + usize::from(deleted > 0));
    let small = scaled(added.min(deleted))?.min(size - 1);
    Ok(if added < deleted {
        (small, size - small)
    } else {
        (size - small, small)
    })
}
