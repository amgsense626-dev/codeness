/// The `codeness plugin` verb grammar, help text, and error bytes.
///
/// This is the presentation/dispatch layer for the plugin CLI: it decides what
/// `plugin`, `plugin <verb>`, `plugin --help`, `plugin bogus`, and the whole
/// `plugin marketplace …` family print and exit with. The action bodies a parsed
/// invocation hands off to (`plugin_list_command`, `plugin_install_command`, …)
/// are untouched — this module owns argv, not effects.
///
/// The pattern is the merged `mcp` one: `rust/mcp.rs`'s `McpVerbSpec` /
/// `McpParseError` / `mcp_parent_help`, dispatched from `commands::mcp_command`
/// (the `McpVerb::NoVerb` / `Help` / `Err` arms). Three things differ here, and
/// each difference is a measured fact rather than a stylistic choice:
///
/// * **Aliases.** Every legacy plugin verb carries `.alias()`es and the parent
///   has `.alias('plugins')` (`src/main.tsx:4141-4269`). Commander renders the
///   FIRST alias into both the usage line and the Commands table as `install|i`
///   (`help.js:162-173`, `:276-291`, both reading `cmd._aliases[0]`) while ALL
///   aliases dispatch (`command.js:1632-1638`). So `alias` is a field here and
///   `mcp` has none. `alias()` with no argument returns `_aliases[0]`, which is
///   why `uninstall`'s second alias (`remove`, then `rm`) never shows.
/// * **A nested command.** `plugin marketplace` is its own `command()` with four
///   verbs and its own `configureHelp(createSortedHelpConfig())`, so this table
///   is a tree with a two-level usage prefix, not a flat list.
/// * **Hidden options.** `.hideHelp()` on `--cowork` (`main.tsx:4140`,
///   `coworkOption()`, added to every plugin LEAF verb but NOT to
///   `marketplaceCmd` itself) changes the LISTING but not the PARSE — and
///   commander's `[options]` term is gated on `cmd.options.length`, the RAW
///   array including hidden entries (`help.js:162-173`). That is why
///   `validate --help` says `[options]` yet lists only `-h, --help`. A parent's
///   own usage line uses a DIFFERENT predicate (`command.js:2264-2277`:
///   `options.length || _helpOption !== null`), so `plugin marketplace` — which
///   declares nothing — shows `[options]` in its own usage while showing no
///   `[options]` inside `plugin --help`'s table.
///
/// **The help option is not an option.** `_findOption` searches `this.options`,
/// and commander's implicit `-h`/`--help` lives in `_helpOption`, not there — so
/// a help token is classified as UNKNOWN by `parseOptions` and is acted on only
/// later, by `_outputHelpIfRequested(parsed.unknown)` (`command.js:1567`). That
/// ordering is load-bearing in three measured ways, and the first draft of this
/// module got all three wrong by treating `-h`/`--help` as a recognised flag:
///
/// * `plugin bogusverb --help` → rc 0, `plugin`'s listing on STDOUT. A help
///   option beats an unknown COMMAND, because `:1567` precedes the
///   `unknownCommand()` arm at `:1602`.
/// * `plugin list extra -h` → rc 0, LIST's help (225 bytes) and not plugin's —
///   because `_findCommand(operands[0])` at `:1540` precedes even `:1567`, so
///   the token is re-scanned at the child.
/// * `plugin --help=x` → rc 1 `error: unknown option '--help=x'` with
///   `(Did you mean --help?)` — `Option.is()` compares the WHOLE token, so
///   `--help=x` is not a help request at all.
///
/// **`enablePositionalOptions` stops the parent's option scan at a subcommand
/// name.** `program` calls it (`main.tsx:908`) and `copyInheritedSettings`
/// propagates it to every subcommand (`command.js:103`), so the gate is live at
/// every level — but both of its arms require the token to match a COMMAND, so at
/// a leaf (which has none) it is inert. Where it bites is the plugin and
/// marketplace levels, and it splits two ways depending on which arm caught the
/// token (`command.js:1819-1830`): a COMMAND name sends the rest to the UNKNOWN
/// list, while `help` pushes the rest into OPERANDS. That asymmetry is why
/// `plugin marketplace bogus` re-dispatches at the marketplace level and reports
/// `unknown command 'bogus'`, whereas `plugin help bogus` reaches
/// `_dispatchHelpCommand("bogus")` and prints the listing at rc 1 instead.
///
/// NOT hoisted into a shared module, deliberately: there is no shared
/// commander-help module in this tree (`mcp.rs` owns the renderer, and while its
/// `box_wrap` is `pub`, `format_item`, the pad rule and the section order are
/// private) and `rust/mcp.rs` is not in this lane's ownership. `locale_compare`,
/// the wrap rule and the sort semantics are re-implemented here with the same
/// caveats recorded in both places; deduplicating the two renderers is an
/// integration step, noted in the lane report.
pub mod plugin_verb {
    use std::collections::BTreeMap;

    /// One option of one verb, as `.option()` / `.addOption()` declared it.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Flag {
        pub short: Option<&'static str>,
        pub long: &'static str,
        /// `option.required` — a value MUST follow. Commander's `optional`
        /// (value may be omitted) is declared by no plugin verb, so one bool
        /// carries the whole distinction.
        pub takes_value: bool,
        /// The declared `<name>`, verbatim, including commander's variadic
        /// spelling `<paths...>`.
        pub value_name: Option<&'static str>,
        pub description: &'static str,
        /// The `.option(…, 'user')` third argument, if any. Rendered as
        /// ` (default: "user")` by `optionDescription` (`help.js:334-345`): a
        /// value-taking option satisfies `showDefault` through `optional`, and
        /// the value is `JSON.stringify`-quoted.
        pub default: Option<&'static str>,
        /// `.hideHelp()` — parsed and accepted, absent from the listing.
        pub hidden: bool,
    }

    impl Flag {
        const fn long_only(long: &'static str, description: &'static str) -> Self {
            Self {
                short: None,
                long,
                takes_value: false,
                value_name: None,
                description,
                default: None,
                hidden: false,
            }
        }

        const fn switch(
            short: Option<&'static str>,
            long: &'static str,
            description: &'static str,
        ) -> Self {
            Self {
                short,
                long,
                takes_value: false,
                value_name: None,
                description,
                default: None,
                hidden: false,
            }
        }

        const fn valued(
            short: Option<&'static str>,
            long: &'static str,
            value_name: &'static str,
            description: &'static str,
        ) -> Self {
            Self {
                short,
                long,
                takes_value: true,
                value_name: Some(value_name),
                description,
                default: None,
                hidden: false,
            }
        }

        /// `coworkOption()` — `new Option('--cowork', …).hideHelp()`.
        const fn hidden_switch(long: &'static str, description: &'static str) -> Self {
            Self {
                short: None,
                long,
                takes_value: false,
                value_name: None,
                description,
                default: None,
                hidden: true,
            }
        }

        const fn with_default(mut self, default: &'static str) -> Self {
            self.default = Some(default);
            self
        }

        /// `optionTerm` — the padded column in `--help`, and the exact string
        /// commander quotes in `error: option '<spec>' argument missing`.
        pub fn spec_label(&self) -> String {
            let mut label = match self.short {
                Some(short) => format!("-{short}, --{}", self.long),
                None => format!("--{}", self.long),
            };
            if self.takes_value {
                label.push_str(&format!(" <{}>", self.value_name.unwrap_or(self.long)));
            }
            label
        }

        pub fn help_description(&self) -> String {
            match self.default {
                Some(default) => format!("{} (default: {:?})", self.description, default),
                None => self.description.to_owned(),
            }
        }

        /// `createSortedHelpConfig`'s `getOptionSortKey` (`main.tsx:900`):
        /// `opt.long?.replace(/^--/,'') ?? opt.short?.replace(/^-/,'') ?? ''`.
        /// Every flag here declares a long name, so the `?? short` arm is dead in
        /// practice — recorded rather than dropped, because a future short-only
        /// flag would sort on a different key than it displays.
        fn sort_key(&self) -> &'static str {
            self.long
        }
    }

    /// `-h, --help`. NOT in any verb's `flags` — commander keeps it in
    /// `_helpOption`, and `visibleOptions` appends it explicitly
    /// (`help.js:196-215`), which is how it reaches the listing while staying
    /// out of `_findOption`. Its description is not commander's default either:
    /// legacy overrides it at `src/main.tsx:977`
    /// (`.helpOption('-h, --help', 'Display help for command')`). Capital `D` is
    /// a ported choice, not vendor behaviour.
    pub const HELP_FLAG: Flag = Flag {
        short: Some("h"),
        long: "help",
        takes_value: false,
        value_name: None,
        description: "Display help for command",
        default: None,
        hidden: false,
    };

    /// The `help [command]` Commands-table row keeps commander's OWN default
    /// description (`command.js:2458`: `description ?? 'display help for
    /// command'`), which legacy never overrode. Lower-case `d`, and the only
    /// place in this file where the two spellings coexist — a real asymmetry in
    /// the measured bytes, not an inconsistency in this table.
    const HELP_ROW_DESCRIPTION: &str = "display help for command";

    /// One command in the tree: the `plugin` parent, `plugin marketplace`, or a
    /// leaf verb.
    ///
    /// `PartialEq`/`Eq` added at integration: `Outcome::Fail { node }` and
    /// `Invocation { verb }` carry `&'static Verb` and derive `PartialEq`,
    /// which the dead lane's never-compiled draft missed (the same two errors
    /// the r54-plugverb worktree hit and fixed). Every field is `&'static str`,
    /// a bool, or a slice ref of same, so field-wise equality is sound.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Verb {
        pub name: &'static str,
        /// `.alias()`es in declaration order. Only `[0]` is rendered; all of
        /// them dispatch.
        pub aliases: &'static [&'static str],
        /// The declared arguments tail, verbatim: `'<path>'`, `'[name]'`, `''`.
        pub args: &'static str,
        pub description: &'static str,
        /// Declared options, EXCLUDING the implicit help flag.
        pub flags: &'static [Flag],
        /// Nested commands. Non-empty makes this node a parent: its listing
        /// gains a `Commands:` section, and a bare invocation prints that
        /// listing on STDERR at rc 1.
        pub children: &'static [Verb],
    }

    impl Verb {
        /// `_findCommand`: name or any alias, exact and case-sensitive.
        /// `plugin LIST` therefore reaches `unknown command 'LIST'` with no
        /// suggestion — measured, and the reason no `to_lowercase` appears here.
        pub fn matches(&self, token: &str) -> bool {
            self.name == token || self.aliases.contains(&token)
        }

        /// `registeredArguments.length` — the arity commander compares the
        /// operand count against.
        fn arity(&self) -> usize {
            self.args.split(' ').filter(|part| !part.is_empty()).count()
        }

        fn required_positionals(&self) -> usize {
            self.args
                .split(' ')
                .filter(|part| part.starts_with('<'))
                .count()
        }

        /// `_checkNumberOfArguments` walks `registeredArguments` in order and
        /// reports the FIRST missing one by `arg.name()`, brackets stripped.
        fn missing_argument_name(&self, got: usize) -> Option<String> {
            self.args
                .split(' ')
                .filter(|part| part.starts_with('<'))
                .nth(got)
                .map(|part| part.trim_matches(|c| c == '<' || c == '>').to_owned())
        }

        /// `subcommandTerm` (`help.js:162-173`): name, first alias, ` [options]`
        /// when `options.length` (hidden entries INCLUDED), then the arguments.
        fn subcommand_term(&self) -> String {
            let mut term = self.name.to_owned();
            if let Some(alias) = self.aliases.first() {
                term.push('|');
                term.push_str(alias);
            }
            if !self.flags.is_empty() {
                term.push_str(" [options]");
            }
            if !self.args.is_empty() {
                term.push(' ');
                term.push_str(self.args);
            }
            term
        }

        fn name_with_first_alias(&self) -> String {
            match self.aliases.first() {
                Some(alias) => format!("{}|{}", self.name, alias),
                None => self.name.to_owned(),
            }
        }

        /// `Command#usage()` with no custom usage set (`command.js:2264-2277`):
        /// `[options]` when `options.length` OR a help option EXISTS — always
        /// true for these nodes, hence always present — then `[command]` per
        /// subcommand level, then the argument names.
        fn usage_tail(&self) -> String {
            let mut parts: Vec<&str> = vec!["[options]"];
            if !self.children.is_empty() {
                parts.push("[command]");
            }
            if !self.args.is_empty() {
                parts.push(self.args);
            }
            parts.join(" ")
        }

        /// This command's visible long options plus `-h, --help` — the exact
        /// candidate pool `unknownOption` walks (`command.js:2078-2093`), which
        /// stops climbing at the first ancestor with `_enablePositionalOptions`
        /// and that ancestor is `program` (`main.tsx:908`). So legacy's global
        /// `-d, --debug [filter]` is never a candidate here, and neither is a
        /// hidden option — which is why `--cowork=false` suggests nothing.
        fn option_candidates(&self) -> Vec<String> {
            let mut longs = vec![HELP_FLAG.long.to_owned()];
            for flag in self.flags.iter().filter(|flag| !flag.hidden) {
                longs.push(flag.long.to_owned());
            }
            longs
        }
    }

    /// `coworkOption()` (`src/main.tsx:4140`), appended to every LEAF verb.
    const COWORK: Flag = Flag::hidden_switch("cowork", "Use cowork_plugins directory");

    /// The four `plugin marketplace` verbs, as `main.tsx:4167-4196` declared
    /// them.
    pub const MARKETPLACE_VERBS: &[Verb] = &[
        Verb {
            name: "add",
            aliases: &[],
            args: "<source>",
            description: "Add a marketplace from a URL, path, or GitHub repo",
            flags: &[
                COWORK,
                Flag::valued(
                    None,
                    "sparse",
                    "paths...",
                    "Limit checkout to specific directories via git sparse-checkout \
                     (for monorepos). Example: --sparse .claude-plugin plugins",
                ),
                Flag::valued(
                    None,
                    "scope",
                    "scope",
                    "Where to declare the marketplace: user (default), project, or local",
                ),
            ],
            children: &[],
        },
        Verb {
            name: "list",
            aliases: &[],
            args: "",
            description: "List all configured marketplaces",
            flags: &[COWORK, Flag::long_only("json", "Output as JSON")],
            children: &[],
        },
        Verb {
            name: "remove",
            aliases: &["rm"],
            args: "<name>",
            description: "Remove a configured marketplace",
            flags: &[COWORK],
            children: &[],
        },
        Verb {
            name: "update",
            aliases: &[],
            args: "[name]",
            description: "Update marketplace(s) from their source - updates all if no name specified",
            flags: &[COWORK],
            children: &[],
        },
    ];

    /// Every `plugin` verb, as `src/main.tsx:4141-4269` declared it.
    ///
    /// The four scope descriptions are DIFFERENT strings and that is not
    /// sloppiness here: `install`/`uninstall` carry a source literal naming
    /// `user, project, or local`; `enable`/`disable` interpolate
    /// `VALID_INSTALLABLE_SCOPES.join(', ')` — `user, project, local`, no Oxford
    /// `or` (`pluginOperations.ts:72`) — and `update` interpolates
    /// `VALID_UPDATE_SCOPES`, which additionally has `managed`. Collapsing them
    /// would make four of the eight measured verb help texts wrong by several
    /// bytes each.
    pub const PLUGIN_VERBS: &[Verb] = &[
        Verb {
            name: "validate",
            aliases: &[],
            args: "<path>",
            description: "Validate a plugin or marketplace manifest",
            flags: &[COWORK],
            children: &[],
        },
        Verb {
            name: "list",
            aliases: &[],
            args: "",
            description: "List installed plugins",
            flags: &[
                COWORK,
                Flag::long_only("json", "Output as JSON"),
                Flag::long_only(
                    "available",
                    "Include available plugins from marketplaces (requires --json)",
                ),
            ],
            children: &[],
        },
        Verb {
            name: "marketplace",
            aliases: &[],
            args: "",
            description: "Manage Claude Code marketplaces",
            // Declares NO option of its own — no `coworkOption()` either, which
            // is why `plugin marketplace --cowork` is an unknown option while
            // `plugin validate --cowork` is not.
            flags: &[],
            children: MARKETPLACE_VERBS,
        },
        Verb {
            name: "install",
            aliases: &["i"],
            args: "<plugin>",
            description: "Install a plugin from available marketplaces (use plugin@marketplace for specific marketplace)",
            flags: &[
                COWORK,
                Flag::valued(
                    Some("s"),
                    "scope",
                    "scope",
                    "Installation scope: user, project, or local",
                )
                .with_default("user"),
            ],
            children: &[],
        },
        Verb {
            name: "uninstall",
            aliases: &["remove", "rm"],
            args: "<plugin>",
            description: "Uninstall an installed plugin",
            flags: &[
                COWORK,
                Flag::valued(
                    Some("s"),
                    "scope",
                    "scope",
                    "Uninstall from scope: user, project, or local",
                )
                .with_default("user"),
                Flag::long_only(
                    "keep-data",
                    "Preserve the plugin's persistent data directory (~/.codeness/plugins/data/{id}/)",
                ),
            ],
            children: &[],
        },
        Verb {
            name: "enable",
            aliases: &[],
            args: "<plugin>",
            description: "Enable a disabled plugin",
            flags: &[
                COWORK,
                Flag::valued(
                    Some("s"),
                    "scope",
                    "scope",
                    "Installation scope: user, project, local (default: auto-detect)",
                ),
            ],
            children: &[],
        },
        Verb {
            name: "disable",
            aliases: &[],
            args: "[plugin]",
            description: "Disable an enabled plugin",
            flags: &[
                COWORK,
                Flag::switch(Some("a"), "all", "Disable all enabled plugins"),
                Flag::valued(
                    Some("s"),
                    "scope",
                    "scope",
                    "Installation scope: user, project, local (default: auto-detect)",
                ),
            ],
            children: &[],
        },
        Verb {
            name: "update",
            aliases: &[],
            args: "<plugin>",
            description: "Update a plugin to the latest version (restart required to apply)",
            flags: &[
                COWORK,
                Flag::valued(
                    Some("s"),
                    "scope",
                    "scope",
                    "Installation scope: user, project, local, managed (default: user)",
                ),
            ],
            children: &[],
        },
    ];

    /// The `plugin` parent — `program.command('plugin').alias('plugins')`.
    pub const PLUGIN: Verb = Verb {
        name: "plugin",
        aliases: &["plugins"],
        args: "",
        description: "Manage Claude Code plugins",
        flags: &[],
        children: PLUGIN_VERBS,
    };

    pub fn find(children: &'static [Verb], token: &str) -> Option<&'static Verb> {
        children.iter().find(|verb| verb.matches(token))
    }

    /// Commander compares with `String.prototype.localeCompare`. As in
    /// `mcp.rs::locale_compare` this implements code-point order, which agrees
    /// with `localeCompare` on every string the probes reached; a locale folding
    /// punctuation differently would reorder the listing and nothing here would
    /// notice. Recorded, not hidden.
    fn locale_compare(left: &str, right: &str) -> std::cmp::Ordering {
        left.chars()
            .collect::<Vec<_>>()
            .cmp(&right.chars().collect::<Vec<_>>())
    }

    /// One row of a help listing.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Item {
        term: String,
        description: String,
    }

    /// `commander.minWidthToWrap` (`help.js:15`).
    const MIN_WIDTH_TO_WRAP: usize = 40;

    /// `Help.boxWrap` (`help.js:656-689`). The rule a naive wrap-at-N misses is
    /// the chunk pattern `/[\s]*[^\s]+/g`: a chunk carries the whitespace AHEAD
    /// of its word, so breaking a line drops the space that would have started
    /// the next one, while a trailing run of whitespace with no word after it
    /// yields no chunk and is dropped.
    fn box_wrap(text: &str, width: usize) -> String {
        if width < MIN_WIDTH_TO_WRAP {
            return text.to_owned();
        }
        let mut out: Vec<String> = Vec::new();
        for raw_line in text.split('\n') {
            let chunks = whitespace_chunks(raw_line);
            let Some((first, rest)) = chunks.split_first() else {
                out.push(String::new());
                continue;
            };
            let mut sum = first.clone();
            let mut sum_width = first.chars().count();
            for chunk in rest {
                let visible = chunk.chars().count();
                if sum_width + visible <= width {
                    sum.push_str(chunk);
                    sum_width += visible;
                    continue;
                }
                out.push(std::mem::take(&mut sum));
                sum = chunk.trim_start().to_owned();
                sum_width = sum.chars().count();
            }
            out.push(sum);
        }
        out.join("\n")
    }

    fn whitespace_chunks(line: &str) -> Vec<String> {
        let mut chunks = Vec::new();
        let chars: Vec<char> = line.chars().collect();
        let mut index = 0usize;
        while index < chars.len() {
            let start = index;
            while index < chars.len() && chars[index].is_whitespace() {
                index += 1;
            }
            if index >= chars.len() {
                break;
            }
            index += 1;
            while index < chars.len() && !chars[index].is_whitespace() {
                index += 1;
            }
            chunks.push(chars[start..index].iter().collect());
        }
        chunks
    }

    /// `Help.preformatted` (`help.js:595-597`): `/\n[^\S\r\n]/` — a line break
    /// followed by horizontal whitespace means the author already wrapped the
    /// text, so `formatItem` leaves it alone entirely. No plugin description
    /// trips it today; the check stays because dropping it would change nothing
    /// now and everything the moment one does.
    fn preformatted(text: &str) -> bool {
        text.chars().zip(text.chars().skip(1)).any(|(left, right)| {
            left == '\n' && right.is_whitespace() && right != '\n' && right != '\r'
        })
    }

    /// `Help.formatItem` (`help.js:611-645`): two spaces, the term padded to
    /// `termWidth`, two spaces, then the description wrapped to
    /// `helpWidth - termWidth - 2 - 2` and continuation-indented by
    /// `termWidth + 2`. At the measured `helpWidth` of 80 that is `76 -
    /// termWidth`, which is why `plugin --help` (termWidth 35) wraps descriptions
    /// at 41 columns while `marketplace --help` (termWidth 29) wraps at 47.
    fn format_item(item: &Item, term_width: usize) -> String {
        if item.description.is_empty() {
            return format!("  {}", item.term);
        }
        let padded = format!("{:<width$}", item.term, width = term_width);
        let remaining = 80usize.saturating_sub(term_width + 4);
        let body = if remaining < MIN_WIDTH_TO_WRAP || preformatted(&item.description) {
            item.description.clone()
        } else {
            box_wrap(&item.description, remaining)
                .replace('\n', &format!("\n{}", " ".repeat(term_width + 2)))
        };
        format!("  {padded}  {}", body.replace('\n', "\n  "))
    }

    /// `Help.padWidth` (`help.js:580-587`): the widest term across this command's
    /// options, global options, subcommands and arguments. `showGlobalOptions` is
    /// never enabled in this codebase, so the global term contributes 0 and
    /// legacy's program-level options correctly stay out of these listings.
    fn pad_width(items: &[Item]) -> usize {
        items
            .iter()
            .map(|item| item.term.chars().count())
            .max()
            .unwrap_or(0)
    }

    /// `Help.formatHelp` (`help.js:399-470`) for the sections this tree uses:
    /// `Usage:`, description, (`Arguments:` — none of these commands give their
    /// arguments a description, so the list is empty and commander prints no
    /// section), `Options:`, `Commands:`. Joining the lines and appending one
    /// newline reproduces the measured single trailing `\n` on every help body.
    fn render_help(usage: &str, description: &str, options: &[Item], commands: &[Item]) -> String {
        let term_width = pad_width(
            &options
                .iter()
                .cloned()
                .chain(commands.iter().cloned())
                .collect::<Vec<_>>(),
        );
        // Blank lines go BEFORE each section, not after the last one: pushing a
        // separator after every section made the final section end in a stray
        // blank line, so every listing carried a trailing `\n\n` where commander
        // writes exactly one newline. Caught by the byte-exact corpus on bare
        // `plugin` (the port emitted one extra newline on every listing).
        let mut lines: Vec<String> = vec![format!("Usage: {usage}")];
        if !description.is_empty() {
            lines.push(String::new());
            lines.push(box_wrap(description, 80));
        }
        if !options.is_empty() {
            lines.push(String::new());
            lines.push("Options:".to_owned());
            lines.extend(options.iter().map(|item| format_item(item, term_width)));
        }
        if !commands.is_empty() {
            lines.push(String::new());
            lines.push("Commands:".to_owned());
            lines.extend(commands.iter().map(|item| format_item(item, term_width)));
        }
        format!("{}\n", lines.join("\n"))
    }

    /// `visibleOptions` + `sortOptions` + the custom `compareOptions`
    /// (`help.js:196-215`, `:84-95`; `main.tsx:896-907`), with the implicit help
    /// flag mixed into the SAME sort — which is why `list --help` reads
    /// `available, help, json` and `install --help` reads `help, scope`.
    fn visible_option_items(verb: &Verb) -> Vec<Item> {
        let mut flags: Vec<&Flag> = verb.flags.iter().filter(|flag| !flag.hidden).collect();
        flags.push(&HELP_FLAG);
        flags.sort_by(|left, right| locale_compare(left.sort_key(), right.sort_key()));
        flags
            .iter()
            .map(|flag| Item {
                term: flag.spec_label(),
                description: flag.help_description(),
            })
            .collect()
    }

    /// `visibleCommands` + `sortSubcommands` (`help.js:38-51`): the children plus
    /// the implicit `help [command]`, sorted by `name()` — the help row takes
    /// part, which is what puts it between `enable` and `install` in the
    /// measured `plugin --help`.
    fn visible_command_items(verb: &Verb) -> Vec<Item> {
        let mut rows: Vec<(&str, Item)> = verb
            .children
            .iter()
            .map(|child| {
                (
                    child.name,
                    Item {
                        term: child.subcommand_term(),
                        // `subcommandDescription` is `cmd.summary() ||
                        // cmd.description()` (`help.js:313-316`); no plugin verb
                        // declares a `summary()`.
                        description: child.description.to_owned(),
                    },
                )
            })
            .collect();
        // The implicit `help [command]` row exists only where a help command
        // exists: commander registers it from `createHelpCommand` guarded on
        // the command having subcommands, so a LEAF's listing has no `Commands:`
        // section at all. Pushing it unconditionally gave
        // `plugin validate --help` a phantom `Commands:\n  help [command]
        // display help for command` block that legacy's capture does not
        // contain — the corpus diff showed exactly those two extra lines.
        if !verb.children.is_empty() {
            rows.push((
                "help",
                Item {
                    term: "help [command]".to_owned(),
                    description: HELP_ROW_DESCRIPTION.to_owned(),
                },
            ));
        }
        // Sorted on the NAME, never on the rendered term: sorting the term would
        // compare `install|i` against `marketplace` including the `|`, which
        // commander never does.
        rows.sort_by(|left, right| locale_compare(left.0, right.0));
        rows.into_iter().map(|(_, item)| item).collect()
    }

    /// `commandUsage` (`help.js:276-291`): every ANCESTOR's plain `name()`, then
    /// this command's name-with-first-alias, then `cmd.usage()`. Ancestors do NOT
    /// carry their aliases — so the prefix reads `codeness plugin` even when the
    /// user typed `codeness plugins`, which is why `plugins --help` is
    /// byte-identical to `plugin --help`.
    fn command_usage(program: &str, ancestors: &[&str], verb: &Verb) -> String {
        let mut usage = program.to_owned();
        for ancestor in ancestors {
            usage.push(' ');
            usage.push_str(ancestor);
        }
        usage.push(' ');
        usage.push_str(&verb.name_with_first_alias());
        usage.push(' ');
        usage.push_str(&verb.usage_tail());
        usage
    }

    /// Resolve a full name path — INCLUDING the node itself, e.g.
    /// `["plugin","marketplace","remove"]` — to the node and its ancestor names.
    /// Elements may be names or aliases, because `help <target>` is matched by
    /// `_findCommand`, which accepts both: measured, `plugin help rm` prints
    /// `uninstall`'s 387-byte help.
    pub fn resolve(path: &[String]) -> Option<(&'static Verb, Vec<&'static str>)> {
        let (first, rest) = path.split_first()?;
        if !PLUGIN.matches(first) {
            return None;
        }
        let mut node = &PLUGIN;
        // `commandUsage`'s chain starts at the TOP command's own name —
        // `plugin marketplace` measures `Usage: codeness plugin marketplace …`,
        // so `plugin` has to be in it even though `first` above was matched,
        // not consumed. The draft seeded this empty and popped the node's own
        // name off the end, so the nested listing printed
        // `codeness marketplace` — 7 bytes short of legacy's 1002 and caught by
        // the byte-exact corpus.
        let mut ancestors: Vec<&'static str> = vec![PLUGIN.name];
        for name in rest {
            node = find(node.children, name)?;
            ancestors.push(node.name);
        }
        // `ancestors` currently ends WITH the node itself; `commandUsage` wants
        // only the chain above it.
        ancestors.pop();
        Some((node, ancestors))
    }

    /// A whole `--help` listing for one node, addressed by its full name path.
    /// Returns `None` for a path that is not in the table — a caller must not be
    /// able to render a listing for a command that does not exist.
    pub fn help_text(program: &str, path: &[String]) -> Option<String> {
        let (node, ancestors) = resolve(path)?;
        Some(render_help(
            &command_usage(program, &ancestors, node),
            node.description,
            &visible_option_items(node),
            &visible_command_items(node),
        ))
    }

    /// The candidate list `unknownCommand()` builds (`command.js:2124-2140`):
    /// each visible command's name plus `command.alias()` — the GETTER, so only
    /// the first alias. `uninstall` contributes `remove` but never `rm`, which is
    /// why `plugin rm2` measures with no suggestion while `plugin removex`
    /// suggests `remove`. The implicit `help` command is a candidate as well
    /// (`plugin helpp` → `(Did you mean help?)`).
    fn command_candidates(children: &[Verb]) -> Vec<String> {
        let mut names = Vec::new();
        for child in children {
            names.push(child.name.to_owned());
            if let Some(alias) = child.aliases.first() {
                names.push((*alias).to_owned());
            }
        }
        names.push("help".to_owned());
        names
    }

    /// `node_modules/commander/lib/suggestSimilar.js`, ported. Optimal-string-
    /// alignment distance (Damerau-Levenshtein where no substring is edited
    /// twice), `maxDistance = 3`, `minSimilarity = 0.4` measured against the
    /// LONGER string, no one-character guesses, ties kept and then sorted, and a
    /// `--`-stripping pass re-applied to the winners. `uinstall` pins the tie
    /// arm: `(Did you mean one of install, uninstall?)` — two candidates at
    /// equal distance, in that order.
    fn suggest_similar(word: &str, candidates: &[String]) -> String {
        const MAX_DISTANCE: usize = 3;
        const MIN_SIMILARITY: f64 = 0.4;
        if candidates.is_empty() {
            return String::new();
        }

        fn edit_distance(a: &[char], b: &[char]) -> usize {
            let (na, nb) = (a.len(), b.len());
            if na.abs_diff(nb) > MAX_DISTANCE {
                return na.max(nb);
            }
            // The matrix is (na+1) rows by (nb+1) columns. The draft built
            // every row with `na+1` slots and then indexed column `j` up to
            // `nb`, which panics whenever the candidate is LONGER than the
            // word — `plugin bogus` against the 7-char candidate `uninstall`
            // was the measured crash (`index out of bounds: the len is 1 but
            // the index is 1`, with a 1-char word). JS grows arrays on write;
            // Rust has to size the row by the column count instead.
            let mut d: Vec<Vec<usize>> = (0..=na).map(|_| vec![0usize; nb + 1]).collect();
            for i in 0..=na {
                d[i][0] = i;
            }
            for j in 0..=nb {
                d[0][j] = j;
            }
            for j in 1..=nb {
                for i in 1..=na {
                    let cost = usize::from(a[i - 1] != b[j - 1]);
                    let mut best = (d[i - 1][j] + 1)
                        .min(d[i][j - 1] + 1)
                        .min(d[i - 1][j - 1] + cost);
                    if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                        best = best.min(d[i - 2][j - 2] + 1);
                    }
                    d[i][j] = best;
                }
            }
            d[na][nb]
        }

        // `Array.from(new Set(candidates))`: de-duplicated, insertion order kept.
        let mut unique: Vec<String> = Vec::new();
        for candidate in candidates {
            if !unique.iter().any(|seen| seen == candidate) {
                unique.push(candidate.clone());
            }
        }
        let searching_options = word.starts_with("--");
        let strip = |value: &str| -> String {
            if searching_options {
                value.trim_start_matches("--").to_owned()
            } else {
                value.to_owned()
            }
        };
        let needle = strip(word);
        let needle_chars: Vec<char> = needle.chars().collect();
        let mut similar: Vec<String> = Vec::new();
        let mut best_distance = MAX_DISTANCE;
        for candidate in unique.iter().map(|name| strip(name)) {
            if candidate.chars().count() <= 1 {
                continue;
            }
            let candidate_chars: Vec<char> = candidate.chars().collect();
            let distance = edit_distance(&needle_chars, &candidate_chars);
            let length = needle_chars.len().max(candidate_chars.len());
            let similarity = (length - distance) as f64 / length as f64;
            if similarity > MIN_SIMILARITY {
                if distance < best_distance {
                    best_distance = distance;
                    similar = vec![candidate];
                } else if distance == best_distance {
                    similar.push(candidate);
                }
            }
        }
        similar.sort_by(|left, right| locale_compare(left, right));
        if searching_options {
            similar = similar.iter().map(|name| format!("--{name}")).collect();
        }
        match similar.len() {
            0 => String::new(),
            1 => format!("\n(Did you mean {}?)", similar[0]),
            _ => format!("\n(Did you mean one of {}?)", similar.join(", ")),
        }
    }

    /// Why plugin argv did not parse, carrying commander's bytes.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum ParseError {
        /// `error: unknown command 'bogus'` — rc 1, stderr.
        UnknownCommand(String),
        /// `error: unknown option '--bogus=1'` — the WHOLE token, `=value`
        /// included, as `plugin --bogus=1` measures.
        UnknownOption(String),
        /// `error: option '-s, --scope <scope>' argument missing`.
        MissingOptionArgument(String),
        /// `error: missing required argument 'path'`.
        MissingArgument(String),
        /// `error: too many arguments for 'list'. Expected 0 arguments but got 1.`
        /// The noun is SINGULAR when the expectation is 1: commander picks the
        /// plural with `expected === 1 ? '' : 's'` (`command.js:2105-2110`), so
        /// `validate a b` reads `Expected 1 argument but got 2.`
        TooManyArguments {
            verb: String,
            expected: usize,
            got: usize,
        },
    }

    impl ParseError {
        /// The stderr body, suggestion attached. The node is needed because both
        /// suggestion pools are the FAILING command's own: `plugin -s user` and
        /// `plugin install x --bogus` raise the same KIND of error against
        /// different candidate lists.
        pub fn message_for(&self, node: &Verb) -> String {
            match self {
                Self::UnknownCommand(name) => {
                    let suggestion = suggest_similar(name, &command_candidates(node.children));
                    format!("error: unknown command '{name}'{suggestion}")
                }
                Self::UnknownOption(name) => {
                    // Suggestions are computed only for `--`-prefixed tokens
                    // (`command.js:2081`), which is why `plugin -s user` names
                    // the option and says nothing else.
                    let suggestion = if name.starts_with("--") {
                        suggest_similar(name, &node.option_candidates())
                    } else {
                        String::new()
                    };
                    format!("error: unknown option '{name}'{suggestion}")
                }
                other => other.first_line(),
            }
        }

        /// Just the first line, without any edit-distance work — what the parser
        /// tests assert, so a change to the suggestion algorithm cannot silently
        /// alter the error the parser is supposed to RAISE.
        pub fn first_line(&self) -> String {
            match self {
                Self::UnknownCommand(name) => format!("error: unknown command '{name}'"),
                Self::UnknownOption(name) => format!("error: unknown option '{name}'"),
                Self::MissingOptionArgument(spec) => {
                    format!("error: option '{spec}' argument missing")
                }
                Self::MissingArgument(name) => {
                    format!("error: missing required argument '{name}'")
                }
                Self::TooManyArguments {
                    verb,
                    expected,
                    got,
                } => {
                    let plural = if *expected == 1 { "" } else { "s" };
                    format!(
                        "error: too many arguments for '{verb}'. Expected {expected} argument{plural} but got {got}."
                    )
                }
            }
        }
    }

    /// What `plugin …` argv resolved to.
    #[derive(Clone, Debug, PartialEq)]
    pub enum Outcome {
        /// Print the listing of `path` on STDOUT, exit 0.
        ShowHelp { path: Vec<String> },
        /// Print it on STDERR and exit 1 — commander's `help({error: true})`
        /// (`command.js:2504-2518`), which is what a parent given no subcommand
        /// does, and also what `help <unknown>` falls through to.
        ShowHelpOnError { path: Vec<String> },
        /// A verb to run.
        Invoke(Invocation),
        /// A usage error on STDERR, rc 1.
        Fail {
            node: &'static Verb,
            error: ParseError,
        },
    }

    /// A parsed verb invocation. `positionals` and `tail` are handed to the
    /// existing action bodies in the shape they already expect, so no body has
    /// to change for this port.
    #[derive(Clone, Debug, PartialEq)]
    pub struct Invocation {
        /// Full name path, each alias already mapped to the verb NAME by the
        /// gate, so the dispatcher keys `marketplace/remove` however the user
        /// spelled it.
        pub path: Vec<String>,
        pub verb: &'static Verb,
        pub positionals: Vec<String>,
        /// The raw tokens after the verb token, verbatim. The bodies scan this
        /// for `--scope`/`--json`/`--keep-data` today and stay unchanged.
        pub tail: Vec<String>,
        /// Parsed option values by long name: a switch present is `Some("true")`,
        /// a value option carries its value.
        pub values: BTreeMap<String, Option<String>>,
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    impl Invocation {
        #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
        pub fn value(&self, long: &str) -> Option<&str> {
            self.values.get(long)?.as_deref()
        }

        pub fn switched(&self, long: &str) -> bool {
            self.values.contains_key(long)
        }

        /// The dispatch key: the path below the parent, joined with `/` —
        /// `list`, `marketplace/remove`, `marketplace/update`.
        pub fn key(&self) -> String {
            self.path[1..].join("/")
        }
    }

    /// Parse `plugin`-level argv — everything after the `plugin`/`plugins` token.
    pub fn parse(argv: &[String]) -> Outcome {
        parse_level(&PLUGIN, &["plugin".to_owned()], argv)
    }

    /// One level of commander's `_parseCommand`, in its line order
    /// (`command.js:1533-1612`): parse options, dispatch a recognised
    /// subcommand, then the `help` command, then `_outputHelpIfRequested`, then
    /// the parent's no-arguments listing, then `unknownOption`/`unknownCommand`.
    ///
    /// `argv` is this node's `this.args`: the tokens AFTER its own verb, at
    /// every level including the top (clap already consumed `plugin`). That is
    /// what commander hands down with
    /// `_dispatchSubcommand(name, operands.slice(1), unknown)` — the line this
    /// module's own comment cites, which the never-compiled draft contradicted
    /// by passing `operands` unsliced AND dropping index 0 at every level, so
    /// every top-level case lost its first token (`plugin help` answered
    /// "unknown command", `plugin bogus` printed the parent listing).
    /// Arity counts `operands` directly: `plugin list extra` still measures
    /// "Expected 0 arguments but got 1", because `extra` is the one operand
    /// the list level sees.
    fn parse_level(node: &'static Verb, path: &[String], argv: &[String]) -> Outcome {
        let body = argv;
        let parsed = match scan(node, body) {
            Scan::MissingArgument(spec) => {
                return Outcome::Fail {
                    node,
                    error: ParseError::MissingOptionArgument(spec),
                };
            }
            Scan::Parsed(parsed) => parsed,
        };
        // `_checkNumberOfArguments` compares `this.args`, not `parsed.operands`.
        let counted = parsed.operands.len() + parsed.unknown.len();
        let head = argv.first().map(String::as_str);

        if let Some(head) = head {
            if let Some(child) = find(node.children, head) {
                // `_dispatchSubcommand(name, operands.slice(1), unknown)` with
                // `operands === []` at this level (the gate already put the verb
                // in `argv`, not in `operands`).
                // `operands[1..]`: operands[0] is THIS child's verb token, and
                // `_dispatchSubcommand` slices it off (the comment above). The
                // draft passed it whole while ALSO dropping index 0 at entry,
                // which is the double-shift this fix removes.
                let mut child_argv: Vec<String> =
                    parsed.operands.get(1..).unwrap_or_default().to_vec();
                child_argv.extend(parsed.unknown.iter().cloned());
                let mut next = path.to_vec();
                next.push(child.name.to_owned());
                return parse_level(child, &next, &child_argv);
            }
            if head == "help" && !node.children.is_empty() {
                // The help TARGET is the token AFTER `help` (`operands[1]`),
                // because under this module's contract `operands` still carries
                // the `help` token itself at index 0 — the draft read
                // `operands.first()`, which under its own (broken) argv
                // contract pointed at the token after help and under the fixed
                // one pointed back at `help`, making `plugin help` print the
                // ERROR listing instead of the stdout one.
                return match parsed.operands.get(1) {
                    None => Outcome::ShowHelp {
                        path: path.to_vec(),
                    },
                    // `if (!subcommandName) this.help()` — an empty string is
                    // falsy in JS, so `plugin help ""` prints to STDOUT at rc 0.
                    Some(target) if target.is_empty() => Outcome::ShowHelp {
                        path: path.to_vec(),
                    },
                    Some(target) => match find(node.children, target) {
                        Some(_) => {
                            let mut next = path.to_vec();
                            next.push(target.clone());
                            Outcome::ShowHelp { path: next }
                        }
                        // Fallback dispatch finds no such command and calls
                        // `this.help({error:true})` on THIS node.
                        None => Outcome::ShowHelpOnError {
                            path: path.to_vec(),
                        },
                    },
                };
            }
        }

        if node.children.is_empty() {
            // A leaf: `_outputHelpIfRequested(parsed.unknown)` (`:1567`), then
            // `checkForUnknownOptions` (`:1581`), then arity (`:1582`), then the
            // action.
            if parsed
                .unknown
                .iter()
                .any(|token| token == "--help" || token == "-h")
            {
                return Outcome::ShowHelp {
                    path: path.to_vec(),
                };
            }
            if let Some(flag) = parsed.unknown.first() {
                return Outcome::Fail {
                    node,
                    error: ParseError::UnknownOption(flag.clone()),
                };
            }
            return check_arguments(node, path, body, &parsed, counted);
        }

        // A parent. `this.args.length === 0 && !_actionHandler` → help at rc 1.
        if counted == 0 {
            return Outcome::ShowHelpOnError {
                path: path.to_vec(),
            };
        }
        if parsed
            .unknown
            .iter()
            .any(|token| token == "--help" || token == "-h")
        {
            // `plugin bogusverb --help`: rc 0 with THIS node's listing, because
            // `_outputHelpIfRequested` at `:1567` precedes `unknownCommand`.
            return Outcome::ShowHelp {
                path: path.to_vec(),
            };
        }
        if let Some(flag) = parsed.unknown.first() {
            // `checkForUnknownOptions()` at `:1611`.
            return Outcome::Fail {
                node,
                error: ParseError::UnknownOption(flag.clone()),
            };
        }
        // `unknownCommand()` reads `this.args[0]`; at this level `operands` is
        // exactly the token that matched no command.
        Outcome::Fail {
            node,
            error: ParseError::UnknownCommand(parsed.operands[0].clone()),
        }
    }

    /// The leaf's `_processArguments`: missing first, then excess. Commander's
    /// `_checkNumberOfArguments` uses `this.args`, so `counted` already folds in
    /// the unknown list — the reason `plugin list -- --json` reports excess
    /// rather than running with `--json` as a directory.
    ///
    /// Under this module's argv contract (`parse_level`'s doc) a level's
    /// operands contain ONLY that node's own arguments: the parent slices the
    /// child's verb token off before descending, and clap already consumed the
    /// top token. So NO subtraction here — the draft's `-1`/`skip(1)` was the
    /// other half of the double-shift, and with it `plugin list extra` counted
    /// zero operands and ran the action (rc 0) where legacy reports
    /// `Expected 0 arguments but got 1`.
    fn check_arguments(
        node: &'static Verb,
        path: &[String],
        argv: &[String],
        parsed: &Parsed,
        counted: usize,
    ) -> Outcome {
        let got = counted;
        if got < node.required_positionals() {
            if let Some(name) = node.missing_argument_name(got) {
                return Outcome::Fail {
                    node,
                    error: ParseError::MissingArgument(name),
                };
            }
        }
        if got > node.arity() {
            return Outcome::Fail {
                node,
                error: ParseError::TooManyArguments {
                    verb: node.name.to_owned(),
                    expected: node.arity(),
                    got,
                },
            };
        }
        // `tail` is the RAW argv after this node's verb, NOT `operands`:
        // consumed options are absent from `operands` (the scan swallows them
        // with their values), and every action body in `commands.rs` re-scans
        // its own argv for `--json` / `--available` / `--scope` / `--sparse`.
        // Deriving `tail` from `operands` made `plugin list --json` reach the
        // action with no flags — which is how three previously-green fixtures
        // failed the moment arity was fixed. The module's own doc-comment for
        // `Invocation::tail` ("the raw tokens after the verb token, verbatim")
        // always said this; the draft's implementation did not.
        let tail: Vec<String> = argv.to_vec();
        let positionals: Vec<String> = parsed
            .operands
            .iter()
            .filter(|token| !is_known_option_shaped(token))
            .cloned()
            .collect();
        let mut positionals = finish_positionals(node, positionals, &parsed.operands);
        positionals.extend(parsed.unknown.iter().filter(|_| false).cloned());
        Outcome::Invoke(Invocation {
            path: path.to_vec(),
            verb: node,
            positionals,
            values: collect_values(node, &tail),
            tail,
        })
    }

    /// A token that looks like an option of this verb cannot be a positional, so
    /// `plugin validate --cowork` measures `missing required argument 'path'`
    /// rather than validating an option. After the FIRST unknown option,
    /// though, commander's `dest` has already switched and those tokens are in
    /// `unknown`, not here.
    fn is_known_option_shaped(token: &str) -> bool {
        token.starts_with('-') && token.chars().count() > 1
    }

    fn finish_positionals(
        _node: &Verb,
        positionals: Vec<String>,
        _operands: &[String],
    ) -> Vec<String> {
        positionals
    }

    /// Option values keyed by long name, last occurrence winning (commander
    /// emits `option:<name>` per occurrence and the listener assigns).
    fn collect_values(node: &Verb, tail: &[String]) -> BTreeMap<String, Option<String>> {
        let mut values = BTreeMap::new();
        let mut index = 0usize;
        while index < tail.len() {
            let token = tail[index].as_str();
            let (name, inline) = match token.split_once('=') {
                Some((head, value)) if head.starts_with("--") => {
                    (head.to_owned(), Some(value.to_owned()))
                }
                _ => (token.to_owned(), None),
            };
            let flag = if let Some(long) = name.strip_prefix("--") {
                node.flags.iter().find(|flag| flag.long == long)
            } else if let Some(short) = name.strip_prefix('-') {
                node.flags.iter().find(|flag| flag.short == Some(short))
            } else {
                None
            };
            if let Some(flag) = flag {
                let value = if flag.takes_value {
                    index += 1;
                    Some(inline.unwrap_or_else(|| tail.get(index).cloned().unwrap_or_default()))
                } else {
                    Some("true".to_owned())
                };
                values.insert(flag.long.to_owned(), value);
            }
            index += 1;
        }
        values
    }

    enum Scan {
        Parsed(Parsed),
        /// `optionMissingArgument` — raised INSIDE `parseOptions`, so it precedes
        /// the help check and every later arm. Carries the option SPEC.
        MissingArgument(String),
    }

    /// What one command's `parseOptions` produced: operands and the unknown
    /// list, WITHOUT the node's own verb token (the caller keeps that separately,
    /// because commander put it in `unknown` one level up).
    struct Parsed {
        operands: Vec<String>,
        /// Its FIRST entry is what commander names in `unknown option`;
        /// everything after it still counts toward the argument total.
        unknown: Vec<String>,
    }

    /// `parseOptions` (`command.js:1730-1855`) for one command, including the
    /// arms a flag-then-positional grammar gets observably wrong:
    ///
    /// * The single-dash combo eats ONE letter and pushes the remainder back, so
    ///   `disable -ax` becomes `-a` then `-x`, and `-x` is what the error names.
    ///   For a value-taking option it is `arg.slice(2)` — `=` included — which is
    ///   why `-s=user` is the scope literal `=user`.
    /// * `--long=value` binds only when the option takes a value, so `--help=x`
    ///   falls through and is reported whole.
    /// * The first unrecognised option switches `dest` to the unknown list and
    ///   every later token joins it, so the error names only the first bad token
    ///   and argument counting cannot pre-empt it.
    /// * A `-h`/`--help` token is NOT found by `_findOption` — it lives in
    ///   `_helpOption` — so it joins the unknown list like any other option,
    ///   which is what makes `_outputHelpIfRequested` the only thing that acts on
    ///   it.
    /// * **`enablePositionalOptions`** stops the scan at a token naming one of
    ///   this command's subcommands, and which list the REST joins depends on the
    ///   arm that caught it (`command.js:1819-1830`): a command name sends them to
    ///   `unknown`, `help` sends them to `operands`. Only a node with children can
    ///   trigger it, so it is inert at a leaf.
    fn scan(node: &Verb, argv: &[String]) -> Scan {
        let mut operands: Vec<String> = Vec::new();
        let mut unknown: Vec<String> = Vec::new();
        let mut queue: std::collections::VecDeque<String> = argv.iter().cloned().collect();
        let mut in_unknown = false;
        while let Some(token) = queue.pop_front() {
            if token == "--" {
                if in_unknown {
                    unknown.push(token);
                    unknown.extend(queue.drain(..));
                } else {
                    operands.extend(queue.drain(..));
                }
                break;
            }
            // The positional gate: `operands.length === 0 && unknown.length === 0`
            // — note that at THIS level `operands`/`unknown` are built from the
            // body only, so the verb token the parent consumed does not block it.
            if operands.is_empty() && unknown.is_empty() {
                let candidate = if token.starts_with('-') {
                    // Commander's exclusion `/^(-h|-?[^=]+=?.*)/`: `-h`, a bare
                    // `-`, or anything containing `=` is never a boundary. A
                    // negative number is not either, but it cannot name a
                    // command, so the outcome is the same.
                    let head = token.trim_start_matches('-');
                    (!head.starts_with('h') && !head.contains('=')).then(|| head.to_owned())
                } else {
                    Some(token.clone())
                };
                if let Some(candidate) = candidate {
                    if find(node.children, &candidate).is_some() {
                        operands.push(token);
                        unknown.extend(queue.drain(..));
                        break;
                    }
                    if !node.children.is_empty() && candidate == "help" {
                        operands.push(token);
                        operands.extend(queue.drain(..));
                        break;
                    }
                }
            }
            let option_like = token.chars().count() > 1 && token.starts_with('-');
            if option_like {
                if let Some(flag) = find_option(node, &token) {
                    if flag.takes_value {
                        let Some(value) = queue.pop_front() else {
                            return Scan::MissingArgument(flag.spec_label());
                        };
                        let _ = value;
                    }
                    continue;
                }
                if token.chars().count() > 2 && !token.starts_with("--") {
                    let head: String = token.chars().take(2).collect();
                    if let Some(flag) = find_option(node, &head) {
                        if !flag.takes_value {
                            let remainder: String = token.chars().skip(2).collect();
                            queue.push_front(format!("-{remainder}"));
                        }
                        continue;
                    }
                }
                if token.starts_with("--") && token.contains('=') {
                    let index = token.find('=').unwrap_or(0);
                    if let Some(flag) = find_option(node, &token[..index]) {
                        if flag.takes_value {
                            continue;
                        }
                    }
                }
                in_unknown = true;
                unknown.push(token);
                continue;
            }
            if in_unknown {
                unknown.push(token);
            } else {
                operands.push(token);
            }
        }
        Scan::Parsed(Parsed { operands, unknown })
    }

    /// `_findOption` — the verb's DECLARED options only, hidden included, and
    /// deliberately NOT `-h`/`--help`.
    fn find_option<'tree>(node: &'tree Verb, token: &str) -> Option<&'tree Flag> {
        if let Some(long) = token.strip_prefix("--") {
            return node.flags.iter().find(|flag| flag.long == long);
        }
        let short = token.strip_prefix('-')?;
        node.flags.iter().find(|flag| flag.short == Some(short))
    }
}
