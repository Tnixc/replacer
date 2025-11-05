use color_print::cprintln;
use rayon::prelude::*;
use regex::Regex;
use serde::Deserialize;
use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use walkdir::WalkDir;
mod args;

#[derive(Debug, Deserialize)]
struct Config {
    pairs: Vec<(String, String)>,
    #[serde(default)]
    ignore: Vec<String>,
    case_sensitive: Option<bool>,
}

#[derive(Debug)]
struct Replacement {
    pub from: Regex,
    pub to: String,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let matches = args::args();
    let case_sensitive = matches.get_flag("case-insensitive");

    let mut config = Config {
        pairs: Vec::new(),
        ignore: Vec::new(),
        case_sensitive: Some(case_sensitive),
    };

    let cli_pairs: Vec<(String, String)> = matches
        .get_many::<(String, String)>("pair")
        .map(|pairs| pairs.cloned().collect())
        .unwrap_or_default();

    if cli_pairs.is_empty() {
        // If no pairs are provided via CLI, try to read from config file
        let config_path = matches.get_one::<String>("config").unwrap();
        let config_content = match fs::read_to_string(config_path) {
            Ok(content) => content,
            Err(e) => {
                cprintln!(
                    "<b><r>Error</></>: Failed to read config file '{}': {}",
                    config_path,
                    e
                );
                return Ok(());
            }
        };

        config = match toml::from_str(&config_content) {
            Ok(c) => c,
            Err(e) => {
                cprintln!("<b><r>Error</></>: Failed to parse config file: {}", e);
                return Ok(());
            }
        };
        config.ignore.push(config_path.to_string());
    } else {
        config.pairs = cli_pairs;
    }

    // Update ignore config based on command-line arguments
    if let Some(ignore_paths) = matches.get_many::<String>("ignore") {
        config.ignore.extend(ignore_paths.cloned());
    }

    // Handle no-ignore paths
    if let Some(no_ignore_paths) = matches.get_many::<String>("no-ignore") {
        let no_ignore_set: HashSet<_> = no_ignore_paths.collect();
        config.ignore.retain(|x| !no_ignore_set.contains(x));
    }

    if config.pairs.is_empty() {
        cprintln!(
            "<b><r>Error</></>: No pairs found in the config file or command-line arguments."
        );
        return Ok(());
    }

    if !config.ignore.contains(&".git".to_string()) {
        config.ignore.push(".git".to_string());
    }

    let case_sensitive = config.case_sensitive.unwrap_or(case_sensitive);

    let replacements: Vec<Replacement> = match config
        .pairs
        .into_iter()
        .map(|(from, to)| {
            let regex_string = if case_sensitive {
                from
            } else {
                format!("(?i){}", from)
            };
            match Regex::new(&regex_string) {
                Ok(regex) => Ok(Replacement { from: regex, to }),
                Err(e) => {
                    cprintln!("<b><r>Error</></>: Invalid regex '{}': {}", regex_string, e);
                    Err(())
                }
            }
        })
        .collect::<Result<Vec<_>, ()>>()
    {
        Ok(r) => r,
        Err(_) => return Ok(()),
    };

    let ignore_patterns: Vec<Regex> = match config
        .ignore
        .iter()
        .filter(|&pattern| pattern.contains('*') || pattern.contains('?'))
        .map(|pattern| match Regex::new(&glob_to_regex(pattern)) {
            Ok(regex) => Ok(regex),
            Err(e) => {
                cprintln!(
                    "<b><r>Error</></>: Invalid glob pattern '{}': {}",
                    pattern,
                    e
                );
                Err(())
            }
        })
        .collect::<Result<Vec<_>, ()>>()
    {
        Ok(p) => p,
        Err(_) => return Ok(()),
    };

    // Configure rayon thread pool with limited parallelism to prevent "too many open files"
    // Use a conservative limit: typically systems allow 1024 open files, we use max 64 threads
    rayon::ThreadPoolBuilder::new()
        .num_threads(num_cpus())
        .build_global()
        .unwrap();

    match matches.get_one::<String>("target") {
        Some(target) => {
            let target_path = Path::new(target);
            if target_path.is_dir() {
                // Wrap shared data in Arc for thread-safe sharing
                let replacements = Arc::new(replacements);
                let ignore = Arc::new(config.ignore);
                let ignore_patterns = Arc::new(ignore_patterns);

                process_directory(target_path, &replacements, &ignore, &ignore_patterns);
            } else if target_path.is_file() {
                op(
                    &PathBuf::from(target),
                    &replacements,
                    &config.ignore,
                    &ignore_patterns,
                );
            } else {
                cprintln!(
                    "<b><r>Error</></>: The specified path '{}' is neither a file nor a directory.",
                    target
                );
            }
        }
        None => {
            // Process stdin and write to stdout
            let stdin = io::stdin();
            let mut stdout = io::stdout();
            for line in stdin.lock().lines() {
                let line = line?;
                let mut modified_line = line;
                for req in &replacements {
                    modified_line = req.from.replace_all(&modified_line, &req.to).to_string();
                }
                writeln!(stdout, "{}", modified_line)?;
            }
        }
    }

    Ok(())
}

/// Determine optimal number of threads based on CPU count
/// Cap at 64 to prevent file descriptor exhaustion
fn num_cpus() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().min(64))
        .unwrap_or(8)
}

/// Check if a path should be ignored based on ignore list and patterns
fn should_ignore(path: &Path, ignore: &[String], ignore_patterns: &[Regex]) -> bool {
    if let Some(file_name) = path.file_name() {
        let file_name_str = file_name.to_string_lossy();

        // Check exact matches
        if ignore.contains(&file_name_str.to_string()) {
            return true;
        }

        // Check glob patterns
        if ignore_patterns
            .iter()
            .any(|pattern| pattern.is_match(&file_name_str))
        {
            return true;
        }
    }
    false
}

/// Process a directory using parallel iteration with walkdir
fn process_directory(
    path: &Path,
    replacements: &Arc<Vec<Replacement>>,
    ignore: &Arc<Vec<String>>,
    ignore_patterns: &Arc<Vec<Regex>>,
) {
    // Collect all file paths first (fast operation)
    let files: Vec<PathBuf> = WalkDir::new(path)
        .into_iter()
        .filter_entry(|e| {
            // Filter directories during traversal for efficiency
            let path = e.path();
            !should_ignore(path, ignore, ignore_patterns)
        })
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .map(|e| e.path().to_path_buf())
        .collect();

    // Process files in parallel with controlled concurrency
    files.par_iter().for_each(|file| {
        op_arc(file, replacements, ignore, ignore_patterns);
    });
}

/// Process a single file with Arc-wrapped data (for parallel processing)
fn op_arc(
    file: &PathBuf,
    reqs: &Arc<Vec<Replacement>>,
    ignore: &Arc<Vec<String>>,
    ignore_patterns: &Arc<Vec<Regex>>,
) {
    let file_name = file.file_name().unwrap().to_string_lossy();

    if ignore.contains(&file_name.to_string())
        || ignore_patterns
            .iter()
            .any(|pattern| pattern.is_match(&file_name))
    {
        return;
    }

    if !file.is_file() {
        cprintln!("<b><r>Error</></>: Operation failed at {}.", file.display());
        return;
    }

    match fs::read_to_string(file) {
        Ok(text) => {
            let mut modified_text = text.clone();
            for req in reqs.iter() {
                modified_text = req.from.replace_all(&modified_text, &req.to).to_string();
            }

            if text != modified_text {
                if let Err(e) = fs::write(file, modified_text) {
                    cprintln!(
                        "<b><r>Error</></>: Failed to write to {}: {}",
                        file.display(),
                        e
                    );
                } else {
                    cprintln!("<b><g>Replaced</></>: {:?}", file);
                }
            } else {
                cprintln!("<b><y>No change</></>: {:?}", file);
            }
        }
        Err(e) => {
            // Only report errors that are not "not a text file" errors
            if e.kind() != std::io::ErrorKind::InvalidData {
                cprintln!(
                    "<b><r>Error</></>: Failed to read {}: {}",
                    file.display(),
                    e
                );
            }
        }
    }
}

/// Process a single file (for non-parallel processing)
fn op(file: &PathBuf, reqs: &[Replacement], ignore: &[String], ignore_patterns: &[Regex]) {
    let file_name = file.file_name().unwrap().to_string_lossy();

    if ignore.contains(&file_name.to_string())
        || ignore_patterns
            .iter()
            .any(|pattern| pattern.is_match(&file_name))
    {
        return;
    }

    if !file.is_file() {
        cprintln!("<b><r>Error</></>: Operation failed at {}.", file.display());
        return;
    }

    match fs::read_to_string(file) {
        Ok(text) => {
            let mut modified_text = text.clone();
            for req in reqs {
                modified_text = req.from.replace_all(&modified_text, &req.to).to_string();
            }

            if text != modified_text {
                if let Err(e) = fs::write(file, modified_text) {
                    cprintln!(
                        "<b><r>Error</></>: Failed to write to {}: {}",
                        file.display(),
                        e
                    );
                } else {
                    cprintln!("<b><g>Replaced</></>: {:?}", file);
                }
            } else {
                cprintln!("<b><y>No change</></>: {:?}", file);
            }
        }
        Err(e) => {
            // Only report errors that are not "not a text file" errors
            if e.kind() != std::io::ErrorKind::InvalidData {
                cprintln!(
                    "<b><r>Error</></>: Failed to read {}: {}",
                    file.display(),
                    e
                );
            }
        }
    }
}

fn glob_to_regex(pattern: &str) -> String {
    let mut regex = String::new();
    regex.push('^');
    for c in pattern.chars() {
        match c {
            '*' => regex.push_str(".*"),
            '?' => regex.push('.'),
            '.' => regex.push_str("\\."),
            _ => regex.push(c),
        }
    }
    regex.push('$');
    regex
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_glob_to_regex() {
        assert_eq!(glob_to_regex("*.txt"), "^.*\\.txt$");
        assert_eq!(glob_to_regex("file?.log"), "^file.\\.log$");
        assert_eq!(glob_to_regex("data.*"), "^data\\..*$");
    }

    #[test]
    fn test_replacement() {
        let replacement = Replacement {
            from: Regex::new("(?i)hello").unwrap(),
            to: "world".to_string(),
        };
        let text = "Hello, HELLO, hello";
        let result = replacement.from.replace_all(text, &replacement.to);
        assert_eq!(result, "world, world, world");
    }

    #[test]
    fn test_ignore_patterns() {
        let ignore_patterns = vec![
            Regex::new(&glob_to_regex("*.log")).unwrap(),
            Regex::new(&glob_to_regex("temp*")).unwrap(),
        ];
        assert!(ignore_patterns[0].is_match("file.log"));
        assert!(!ignore_patterns[0].is_match("file.txt"));
        assert!(ignore_patterns[1].is_match("temp_file"));
        assert!(!ignore_patterns[1].is_match("file_temp"));
    }
}
