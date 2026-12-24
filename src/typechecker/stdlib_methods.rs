//! Argument-label validation shared by stdlib method-inference paths.
//!
//! The per-stdlib-type method-resolution arms invoked from
//! `infer_method_call` live in sibling submodules:
//! `stdlib_seq` (String, Slice), `stdlib_map` (Map / Entry / SortedSet /
//! Set), `stdlib_iter` (Iterator), and `stdlib_io` (Regex / HTTP /
//! channels). All of them call into `validate_labels` defined here.

use crate::ast::*;
use crate::token::Span;

use super::TypeErrorKind;

impl<'a> super::TypeChecker<'a> {
    // ── Label Validation ────────────────────────────────────────

    pub(super) fn validate_labels(
        &mut self,
        args: &[CallArg],
        param_names: &[Option<String>],
        _span: &Span,
    ) {
        let mut seen_label = false;
        let mut seen_unlabeled_after_label = false;

        for (i, arg) in args.iter().enumerate() {
            if let Some(ref label) = arg.label {
                if seen_unlabeled_after_label {
                    self.type_error(
                        "labeled arguments must be contiguous — cannot have unlabeled arguments between labeled ones".to_string(),
                        arg.span,
                        TypeErrorKind::NonContiguousLabels,
                    );
                }
                seen_label = true;

                // Check label matches parameter name at this position
                if i < param_names.len() {
                    if let Some(ref pname) = param_names[i] {
                        if label != pname {
                            let message = format!(
                                "label '{}' does not match parameter '{}' at position {}",
                                label,
                                pname,
                                i + 1
                            );
                            // A label close to this position's parameter
                            // is that name mistyped, and the fix renames
                            // it. A label that exactly names another
                            // parameter is a reordering attempt, which
                            // renaming would silently re-mean, so it
                            // keeps the bare error.
                            let names_another =
                                param_names.iter().flatten().any(|other| other == label);
                            let close =
                                crate::edit_distance::suggest_similar(label, &[pname.as_str()]);
                            // Exact label token only when the value
                            // follows `label:`/`label: ` directly; raw
                            // `r#label` or odd spacing is help-only.
                            let gap = arg.value.span.offset.saturating_sub(arg.span.offset);
                            let exact = gap == label.len() + 1 || gap == label.len() + 2;
                            match (names_another, close) {
                                (false, Some(_)) if !exact => self.type_error(
                                    format!("{message}; did you mean '{pname}'?"),
                                    arg.span,
                                    TypeErrorKind::LabelMismatch,
                                ),
                                (false, Some(_)) => self.type_error_with_fix_it(
                                    format!("{message}; did you mean '{pname}'?"),
                                    arg.span,
                                    TypeErrorKind::LabelMismatch,
                                    super::FixIt {
                                        // `arg.span` covers `label: value`;
                                        // the rename is the label alone.
                                        span: Span {
                                            length: label.len(),
                                            ..arg.span
                                        },
                                        replacement: pname.clone(),
                                    },
                                ),
                                _ => {
                                    self.type_error(message, arg.span, TypeErrorKind::LabelMismatch)
                                }
                            }
                        }
                    } else {
                        self.type_error(
                            format!("parameter at position {} cannot be labeled (destructuring pattern)", i + 1),
                            arg.span,
                            TypeErrorKind::LabelMismatch,
                        );
                    }
                }
            } else if seen_label {
                seen_unlabeled_after_label = true;
            }
        }
    }
}
