# Community launch checklist

This is a preparation document, not a record of publication.

## Repository metadata

Description: Open-source embedded key-value storage engine built from scratch in Rust, with LSM-tree, MVCC, crash recovery, incremental backups and PITR. Contributors welcome.

Topics: rust database storage-engine database-engine embedded-database key-value-store lsm-tree mvcc wal open-source systems-programming zero-dependencies local-first cross-platform crash-recovery point-in-time-recovery database-internals contributors-welcome backup transactions

Enable Discussions in repository settings, then create an introduction, ideas and architecture Q&A. Keep vulnerability reports private.

## Reddit (r/rust)

Suggested subject: ForgeDB: an embedded LSM storage engine built from scratch in Rust — feedback on recovery and storage internals.

Discuss the actual architecture, how to try v1.10.0, limitations, and a specific technical question for the community. Disclose AI assistance where required and check current subreddit rules before posting.

## DEV Community

Suggested title: Building ForgeDB: LSM storage, MVCC and point-in-time recovery in Rust.

Cover the write path, WAL durability modes, snapshot isolation, an executable PITR example, compatibility trade-offs, and open contribution tasks. Include raw benchmark evidence only with its scope and caveats.

## Show HN

The maintainer should write the submission personally in accordance with Hacker News guidelines. Focus on the working software, why it was built, a reproducible demo and current limitations. Do not request upvotes or use automated comments.

## Awesome Rust

Candidate entry for the database section:

- [Onmaynec/ForgeDB](https://github.com/Onmaynec/ForgeDB) — An embedded LSM-tree key-value storage engine built from scratch in Rust with MVCC, crash recovery and point-in-time recovery.

Check the upstream contribution guidelines, existing entries and eligibility before submitting a fork-based pull request. Inclusion is decided by upstream maintainers.

## Registry

Follow [REGISTRY.md](REGISTRY.md). Verify all proposed package names, publish in dependency order only after package inspection and dry runs, and do not claim crates.io availability before verification.
