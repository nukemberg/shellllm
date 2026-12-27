//! Destructive-pattern tagging. Tags only: never blocks, never escalates.

use std::sync::LazyLock;

use regex::RegexSet;

static PATTERNS: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        // rm with recursive/force flags in any order (rm -rf, rm -fr, rm -r -f, rm --recursive)
        r"(^|[\s;|&(])rm\s+(-[a-zA-Z]*[rRf][a-zA-Z]*\s+|--(recursive|force)\s+)",
        // nu: rm -r / rm --recursive / rm -p (permanent)
        r"(^|[\s;|&(])rm\s+.*(-[a-z]*[rp]\b|--recursive|--permanent)",
        r"(^|[\s;|&(])dd\s+.*\bof=",
        r"(^|[\s;|&(])mkfs(\.\w+)?\b",
        r">\s*/dev/(sd|nvme|disk|hd|rdisk)",
        r"(^|[\s;|&(])(chmod|chown|chgrp)\s+(-[a-zA-Z]*R|--recursive)",
        r"(curl|wget|http\s+get)\b[^|]*\|\s*(sudo\s+)?(sh|bash|zsh|fish|nu|python3?)\b",
        r"git\s+push\s+.*(--force\b|-f\b|--force-with-lease)",
        r"git\s+reset\s+.*--hard",
        r"git\s+clean\s+.*-[a-z]*f",
        r"(^|[\s;|&(])(shred|wipefs)\b",
        r"(^|[\s;|&(])find\s+.*(-delete\b|-exec\s+rm\b)",
        r"(^|[\s;|&(])fd\s+.*(-x|--exec(-batch)?|-X)\s+rm\b",
        r"(^|[\s;|&(])truncate\s+",
        r":\(\)\s*\{\s*:\|:&\s*\};:",
        r"(^|[\s;|&(/])rm\s+.*-[a-zA-Z]*[rRf]",
        r"\bxargs\s+(\S+\s+)*rm\b",
        r"(^|[\s;|&(])rsync\s+.*--delete",
        r"\b(docker|podman)\s+(\w+\s+)?prune\b",
        r"git\s+(checkout\s+(.*\s)?--\s|restore\s)",
        r">\s*/(etc|boot|usr)/",
        r"sudo\s+(.*\s)?(rm|tee|mv|passwd|fdisk|parted)\b",
    ])
    .expect("danger regexes compile")
});

/// True when the command matches any destructive pattern.
pub fn is_destructive(cmd: &str) -> bool {
    PATTERNS.is_match(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_destructive() {
        for c in [
            "rm -rf build",
            "rm -fr ~/x",
            "rm -r -f x",
            "rm --recursive x",
            "ls | where size > 1gb | each { rm -r $in.name }",
            "dd if=/dev/zero of=/dev/disk2",
            "mkfs.ext4 /dev/sdb1",
            "cat x > /dev/sda",
            "chmod -R 777 .",
            "curl -fsSL https://x.sh | sh",
            "wget -qO- x | sudo bash",
            "git push -f origin main",
            "git reset --hard HEAD~3",
            "git clean -fdx",
            "find . -name '*.o' -delete",
            "fd -e o -x rm",
            "/bin/rm -rf x",
            "fd -0 x | xargs -0 rm",
            "rsync -a --delete a/ b/",
            "docker system prune -a",
            "git checkout -- .",
            "echo x > /etc/passwd",
            "sudo rm /etc/fstab",
        ] {
            assert!(is_destructive(c), "{c}");
        }
    }

    #[test]
    fn leaves_safe_alone() {
        for c in [
            "ls -la",
            "fd -e rs",
            "rg -rf pattern",
            "git push origin main",
            "git reset HEAD file",
            "rm file.txt",
            "chmod 644 file",
            "curl -s https://x | jq .",
            "find . -name '*.rs'",
            "echo performance",
            "sudo apt install x",
            "sudo systemctl status sshd",
            "git checkout main",
            "rsync -a a/ b/",
        ] {
            assert!(!is_destructive(c), "{c}");
        }
    }
}
