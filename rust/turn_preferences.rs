use regex::Regex;
use std::sync::LazyLock;

/// Avoid splitting filenames such as SKILL.md or verification.md into directives.
pub(crate) fn sentences(request: &str) -> impl Iterator<Item = &str> {
    static END: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"[。；;！!？?\n]+|\.(?:\s|$)").expect("preference sentence boundary")
    });
    END.split(request)
}

/// Explanations and questions about restrictions do not set turn preferences.
pub(crate) fn describes_preferences(clause: &str) -> bool {
    static DESCRIPTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?x)(?:
                (?:为什么|为何|怎样|如何|怎么|是否)\s*(?:要|需要|能|才能|可以)?\s*
                    (?:禁止|禁用|启用|允许|跳过|使用|调用)
                | \b(?:how|why)\s+(?:(?:do|does|can|could|would|should)\s+
                    (?:i|we|you|they|one|anyone|someone|users?|people)\s+|to\s+)?
                    (?:disable|enable|skip|avoid|allow)\b
                | \b(?:lets?|allows?|enables?)\s+(?:people|users?|me|you|us|them)\s+(?:to\s+)?
                    (?:disable|enable|skip|avoid|allow)\b
            )",
        )
        .expect("preference description")
    });
    DESCRIPTION.is_match(clause)
}

/// Only an explicit, blanket opt-out in this prompt disables the Skill tool.
pub(crate) fn user_declines_skills(prompt: &str) -> bool {
    skill_decline_update(prompt) == Some(true)
}

/// Mid-turn messages without a directive preserve the previous user choice.
/// An explicit reversal removes only the current turn's extra restriction.
pub(crate) fn skill_decline_update(prompt: &str) -> Option<bool> {
    static DIRECTIVE: LazyLock<Regex> = LazyLock::new(|| {
        // An ASCII boundary permits "skill完成" but rejects "skillful" and "skill_id".
        Regex::new(
            r"(?x)
            ^skills?\s+(?:is|are)\s+allowed(?-u:\b)
            | ^(?:skills?|技能)\s*(?:可以|允许)\s*(?:使用|用|调用)
            |
            (?:
                (?P<deny>
                    (?:不得|禁止|严禁|不允许|不准|不要|不能|请勿|切勿|别|不)\s*(?:使用|用|调用|启用)
                    | 禁用 | 禁止 | 严禁
                    | (?-u:\b)(?:
                        (?:do\s+not|don't|never|must\s+not)\s+(?:use|invoke|call|enable)
                        | disable | skip | avoid\s+using | without(?:\s+using)? | use\s+no
                    )\s+
                    | ^(?:please\s+)?no\s+
                )
                | (?:不要|别|请勿|不得)\s*(?:禁用|禁止使用)
                | (?-u:\b)(?:do\s+not|don't|never)\s+(?:disable|skip)\s+
                | (?:
                    (?:^|请|可以|允许|还是|继续|恢复|改为|必须|重新)\s*(?:使用|用|调用|启用)
                    | (?:^|(?-u:\b)(?:please|may|can|must|should|do|actually|instead|now|but|then)\s+)
                      (?:use|invoke|call|enable|allow)\s+
                  ) (?:\s*(?:the\s+)?[a-z0-9_-]+\s+)?
            )
            \s*(?:(?:任何|所有|一切|全部)\s*(?:的\s*)?|(?:any|all|a)\s+)?
            (?:skills?(?-u:\b)|技能|the\s+skill\s+tool(?-u:\b))",
        )
        .expect("skill use directive")
    });
    static NON_DIRECTIVE_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?x)(?:不|不要|别|请勿|不能|不必|不得|禁止|无需|不是|并非|没有|没说|如何|怎么|是否
                | \b(?:not|don't|never|avoid|i|we|they|how\s+to|works?))\s*$",
        )
        .expect("negated or descriptive skill directive")
    });
    static EXCEPTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"除非|除了|除[^，,]{0,32}外|[^无]例外|(?-u:\b)(?:except|unless|other\s+than|apart\s+from)(?-u:\b)",
        )
        .expect("skill exception")
    });
    static ADJACENT_EXCEPTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?x)^(?:
                (?:除非|unless\s+).+
                | (?:除了?\s*|(?:except(?:\s+for)?|other\s+than|apart\s+from)\s+)
                    (?:the\s+)?[\w-]+(?:\s+skills?)?
                | [\w-]+\s*(?:除外|例外)
            )$",
        )
        .expect("standalone skill exception")
    });
    static CONTINUATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?x)^\s*(?:$|[\p{Han}--[树表]]
                | (?:in|on)\s+this\s+(?:task|turn|request|prompt)\b
                | (?:if|as)\s+(?:needed|necessary)\b
                | (?:for|to|this|here|now|again|instead|please|allowed|and|but|or|except|unless)\b
                | (?:whatsoever|at\s+all)\b)",
        )
        .expect("end of skill target")
    });

    let mut request = crate::unquoted_verification_request(prompt);
    request.make_ascii_lowercase();
    if !request.contains("skill") && !request.contains("技能") {
        return None;
    }

    let mut declined = None;
    for sentence in sentences(&request) {
        // An exception in an unrelated command must not lift the Skill restriction.
        let is_exception = |s: &str| EXCEPTION.is_match(s) && ADJACENT_EXCEPTION.is_match(s);
        let mut clauses = sentence.split([',', '，', '、']).map(str::trim).peekable();
        let mut previous = "";
        while let Some(clause) = clauses.next() {
            let prior = previous;
            previous = clause;
            if (!clause.contains("skill") && !clause.contains("技能"))
                || describes_preferences(clause)
            {
                continue;
            }
            let has_exception = EXCEPTION.is_match(clause)
                || is_exception(prior)
                || clauses.peek().is_some_and(|next| is_exception(next));
            for directive in DIRECTIVE.captures_iter(clause) {
                let matched = directive.get(0).expect("whole skill directive");
                if NON_DIRECTIVE_PREFIX.is_match(&clause[..matched.start()])
                    || !CONTINUATION.is_match(&clause[matched.end()..])
                {
                    continue;
                }
                // A later explicit permission or exception supersedes an earlier ban.
                declined = Some(directive.name("deny").is_some() && !has_exception);
            }
        }
    }
    declined
}

#[cfg(test)]
mod tests {
    use super::{skill_decline_update, user_declines_skills};

    #[test]
    fn blanket_skill_opt_outs_accept_mixed_case_and_adjacent_han() {
        for prompt in [
            "本轮不得使用任何skill完成任务",
            "请勿 调用 任何 Skills。",
            "禁止使用任何技能，直接回答。",
            "只读检查，别用SKILL！",
            "本轮禁用所有skill，绝无例外。",
            "除了标题，正文不要修改，本轮不得使用任何skill。",
            "Do not use skills, edit all files except README.",
            "Please DO NOT use any Skills for this task.",
            "Don’t invoke a skill.",
            "Do this without using any skills.",
            "No skills, please.",
        ] {
            assert!(user_declines_skills(prompt), "{prompt}");
        }
    }

    #[test]
    fn mentions_quotations_and_scoped_restrictions_leave_skills_available() {
        for prompt in [
            "这里没有任何skill",
            "There are no skills in this directory.",
            "No skills available.",
            "No skills in this directory.",
            "This also works without skills.",
            "Explain how to disable skills.",
            "如何禁用Skill？",
            "不要使用技能树",
            "Do not use skillful language.",
            "不要使用skill-creator",
            "Do not use SKILL.md as a template.",
            "不要使用浏览器 skill",
            "翻译『不得使用任何skill』。",
            "Explain \"do not use skills\".",
            "```\nDon't use skills.\n```",
            "并不是不要使用任何skill",
            "不要禁用 Skills",
            "Don't disable skills.",
            "除了 pdf，其余任务不要使用任何 skill。",
            "不得使用任何skill，除非用户指定。",
            "不要使用任何 Skill，PDF 除外。",
            "禁止使用任何 Skill，PDF 例外。",
            "Do not use any skills except PDF.",
        ] {
            assert!(!user_declines_skills(prompt), "{prompt}");
        }
    }

    #[test]
    fn mid_turn_skill_updates_distinguish_silence_from_a_reversal() {
        for (prompt, expected) in [
            ("本轮不得使用任何skill", Some(true)),
            ("Do not call any skills.", Some(true)),
            ("请继续。", None),
            ("解释‘请使用 Skill’的意思。", None),
            ("There are no skills here.", None),
            ("请恢复使用 Skills。", Some(false)),
            ("You may use skills now.", Some(false)),
        ] {
            assert_eq!(skill_decline_update(prompt), expected, "{prompt}");
        }
    }

    #[test]
    fn last_explicit_unquoted_instruction_wins_within_this_prompt() {
        for (prompt, expected) in [
            ("不要使用任何skill，改为允许使用 Skill。", false),
            ("可以使用技能，但本轮不得使用任何Skill。", true),
            ("Do not use skills. Actually, use skills.", false),
            (
                "Do not use skills but you may use the PDF skill if needed.",
                false,
            ),
            ("No skills. Correction, skills are allowed.", false),
            ("本轮禁用skill。改口，Skill 可以用。", false),
            ("禁用skill，改口了，请不要禁用skill。", false),
            ("Disable skills. Actually don't disable skills.", false),
            ("Use skills but don't use any skills.", true),
            ("Do not use skills. Explain how to use skills.", true),
            ("不要使用任何skill。原文是‘请使用skills’。", true),
            ("请继续。", false),
        ] {
            assert_eq!(user_declines_skills(prompt), expected, "{prompt}");
        }
    }
}
