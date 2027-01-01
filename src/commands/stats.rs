use std::{
    collections::{BTreeSet, VecDeque},
    io::Write,
    path::PathBuf,
};

use clap::Subcommand;
use jiff::tz::TimeZone;

use crate::cache::Cache;

#[derive(Subcommand, Clone, Copy)]
pub enum Stats {
    /// Print the total size of all files excluded from the backup
    Size {
        /// Print a human readable size
        #[arg(short, long)]
        humanize: bool,
    },
    /// Print the date and time of the last cache update
    LastUpdate,
}

pub fn execute(cache: &Cache, writer: &mut impl Write, stat: Stats) -> anyhow::Result<()> {
    let paths = cache.paths()?;
    match stat {
        Stats::Size { humanize } => {
            let total = fetch_total_size(&paths)?;
            if humanize {
                writeln!(writer, "{}", bytesize::ByteSize::b(total))?;
            } else {
                writeln!(writer, "{total}")?;
            }
        }
        Stats::LastUpdate => match cache.last_update()? {
            Some(last_update) => {
                let local_time = last_update.to_zoned(TimeZone::system());

                writeln!(writer, "{}", local_time.strftime("%F %T%.f %:z"))?;
            }
            None => writeln!(writer, "never")?,
        },
    }
    Ok(())
}

fn fetch_total_size(paths: &[PathBuf]) -> anyhow::Result<u64> {
    let mut total = 0u64;
    let mut files_to_process: BTreeSet<PathBuf> = paths
        .iter()
        .filter(|path| path.is_file())
        .cloned()
        .collect();
    let mut dirs_to_process: VecDeque<PathBuf> =
        paths.iter().filter(|path| path.is_dir()).cloned().collect();

    while let Some(dir_to_process) = dirs_to_process.pop_front() {
        for entry in std::fs::read_dir(dir_to_process)?.flatten() {
            // Use the directory entry's own file type so symlinks are not
            // followed.
            // Previously we were using Path::is_file and Path::is_dir but
            // thoses are following symlinks.
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_file() {
                files_to_process.insert(entry.path());
            } else if file_type.is_dir() {
                dirs_to_process.push_back(entry.path());
            }
        }
    }

    for file in &files_to_process {
        if let Ok(metadata) = file.metadata() {
            total = total.saturating_add(metadata.len());
        }
    }

    Ok(total)
}

#[cfg(test)]
mod tests {
    use temp_dir_builder::TempDirectoryBuilder;

    use crate::{cache::Cache, commands::stats::Stats};

    #[test]
    fn test_execute() {
        let mut builder = TempDirectoryBuilder::default();
        let a = builder.add_text_file("a", "a");
        let dir = builder.add_directory("dir");
        builder.add_text_file("dir/b", "bb");
        builder.add_text_file("c", "ccc");
        let temp_dir = builder.build().unwrap();
        let mut cache = Cache::open_in_memory().unwrap();
        let a = temp_dir.path_of(&a);
        let dir = temp_dir.path_of(&dir);
        cache
            .add_paths(crate::cache::tests::orphans([a, dir]).into_iter())
            .unwrap();
        let mut buffer = vec![];
        let stat_command = Stats::Size { humanize: false };
        super::execute(&cache, &mut buffer, stat_command).unwrap();
        let buffer_text = String::from_utf8(buffer).unwrap();
        let size: u64 = buffer_text.trim().parse().unwrap();

        assert_eq!(3, size);
    }

    #[test]
    fn test_execute_size_humanize() {
        let mut builder = TempDirectoryBuilder::default();
        let a = builder.add_text_file("a", "abc");
        let temp_dir = builder.build().unwrap();
        let mut cache = Cache::open_in_memory().unwrap();
        cache
            .add_paths(crate::cache::tests::orphans([temp_dir.path_of(&a)]).into_iter())
            .unwrap();
        let mut buffer = vec![];

        super::execute(&cache, &mut buffer, Stats::Size { humanize: true }).unwrap();

        assert_eq!("3 B", String::from_utf8(buffer).unwrap().trim());
    }

    #[test]
    fn test_execute_size_nested_directory() {
        let mut builder = TempDirectoryBuilder::default();
        let top = builder.add_directory("top");
        builder.in_directory(&top, |builder| {
            builder.add_text_file("sub/deep", "xyz");
            builder.add_text_file("shallow", "ab");
        });
        let temp_dir = builder.build().unwrap();
        let mut cache = Cache::open_in_memory().unwrap();
        cache
            .add_paths(crate::cache::tests::orphans([temp_dir.path_of(&top)]).into_iter())
            .unwrap();
        let mut buffer = vec![];

        super::execute(&cache, &mut buffer, Stats::Size { humanize: false }).unwrap();

        let size: u64 = String::from_utf8(buffer).unwrap().trim().parse().unwrap();
        assert_eq!(5, size);
    }

    #[test]
    fn test_execute_last_update_never() {
        let cache = Cache::open_in_memory().unwrap();
        let mut buffer = vec![];

        super::execute(&cache, &mut buffer, Stats::LastUpdate).unwrap();

        assert_eq!("never", String::from_utf8(buffer).unwrap().trim());
    }

    #[test]
    fn test_execute_last_update() {
        let mut cache = Cache::open_in_memory().unwrap();
        cache.add_paths(std::iter::empty()).unwrap();
        let mut buffer = vec![];

        super::execute(&cache, &mut buffer, Stats::LastUpdate).unwrap();

        assert_ne!("never", String::from_utf8(buffer).unwrap().trim());
    }

    #[test]
    fn test_fetch_total_size_does_not_follow_symlinks_outside_directory() {
        let mut builder = TempDirectoryBuilder::default();
        let outside = builder.add_directory("outside");
        builder.add_text_file("outside/big.txt", "0123456789");
        let excluded = builder.add_directory("excluded");
        // A symlink inside the excluded directory pointing at an unrelated tree.
        builder.add_symlink_to("excluded/link", &outside);
        let temp_dir = builder.build().unwrap();
        let excluded = temp_dir.path_of(&excluded);

        let total = super::fetch_total_size(&[excluded]).unwrap();

        assert_eq!(
            0, total,
            "fetch_total_size followed a symlink and counted files outside the excluded directory"
        );
    }
}
