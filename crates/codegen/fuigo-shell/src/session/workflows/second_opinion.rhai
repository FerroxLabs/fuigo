let meta = #{
    name: "second-opinion",
    description: "Ask another model for a read-only second opinion on this conversation",
    when_to_use: "The user asks for a second opinion. /second-opinion <question>.",
    phases: [
        #{ title: "Advise", detail: "One read-only agent reads the conversation and answers" },
    ],
};

fn text_or_empty(s) {
    if type_of(s) != "string" { return ""; }
    s.trim();
    s
}

let usage = "No question was provided. Run /second-opinion <question>, or pass args.question.";
if args == () {
    pause("verification", usage);
}
let question = text_or_empty(args.question);
if question == "" { question = text_or_empty(args.objective); }
if question == "" { question = text_or_empty(args.query); }
if question == "" {
    pause("verification", usage);
}
let model = text_or_empty(args.model);

phase("Advise");
let opts = #{
    label: "advisor",
    phase: "Advise",
    fork_context: true,
    capability_mode: "read-only",
};
if model != "" { opts.model = model; }
let advice = agent(
    "Give an independent second opinion on the conversation so far. Do not assume that the earlier "
        + "answers are right: check the claims that matter against the files. Change nothing. Say what "
        + "you agree with, what you would do differently and why, and end with one recommendation. Keep it "
        + "under 400 words.\n\n"
        + "Question:\n" + question,
    opts,
);
// Keep the full answer on disk when the one-line preview might exceed the 4 KiB reminder.
let words = advice.output;
if advice.success && words.len() > 850 { write_scratch_file("report.md", words); }
words.replace("\x1b", " ");
let preview = "";
for word in words.sub_string(0, 3500).split() {
    preview += if preview == "" { word } else { " " + word };
}
if words.len() > 3500 { preview += "… [cut]"; }
if !advice.success {
    throw "The advisor did not answer. Its words: " + preview;
}
let report = if model != "" {
    "Second opinion from " + model + ": " + preview
} else {
    "For a more independent view, set workflows.advisor_model to a model from another vendor.\n\n"
        + "Second opinion from this session's own model: " + preview
};
complete(#{ report: report });
