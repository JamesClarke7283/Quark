// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Capabilities: what Quark announces to a server and what the server
//! announces back.
//!
//! The client side is honest: a capability is announced only when the code
//! behind it exists in this crate. The server side is read leniently, field
//! by field from the raw JSON, so that one unexpected value in a newer
//! protocol revision cannot cost the user the whole server.

use std::{path::Path, sync::Arc};

use lsp_types::{
    ClientCapabilities, ClientInfo, CodeActionCapabilityResolveSupport,
    CodeActionClientCapabilities, CodeActionKindLiteralSupport, CodeActionLiteralSupport,
    CompletionClientCapabilities, CompletionItemCapability, CompletionItemCapabilityResolveSupport,
    CompletionItemKind, CompletionItemKindCapability, CompletionItemTag, DiagnosticTag,
    DidChangeWatchedFilesClientCapabilities, DocumentSymbolClientCapabilities,
    DynamicRegistrationClientCapabilities, GeneralClientCapabilities, GotoCapability,
    HoverClientCapabilities, InitializeParams, InlayHintClientCapabilities, MarkupKind,
    ParameterInformationSettings, PrepareSupportDefaultBehavior,
    PublishDiagnosticsClientCapabilities, RenameClientCapabilities, ResourceOperationKind,
    SemanticTokenModifier, SemanticTokenType, SemanticTokensClientCapabilities,
    SemanticTokensClientCapabilitiesRequests, SemanticTokensFullOptions,
    SignatureHelpClientCapabilities, SignatureInformationSettings, SymbolKind,
    SymbolKindCapability, TagSupport, TextDocumentClientCapabilities,
    TextDocumentSyncClientCapabilities, TokenFormat, WindowClientCapabilities,
    WorkspaceClientCapabilities, WorkspaceEditClientCapabilities, WorkspaceFolder,
    WorkspaceSymbolClientCapabilities,
};
use serde_json::{Value, json};

use crate::{
    encoding::PositionEncoding,
    servers::{ServerKind, ServerSpec},
    uri,
};

/// Every symbol kind of the protocol; Quark has an icon for each.
const SYMBOL_KINDS: [SymbolKind; 26] = [
    SymbolKind::FILE,
    SymbolKind::MODULE,
    SymbolKind::NAMESPACE,
    SymbolKind::PACKAGE,
    SymbolKind::CLASS,
    SymbolKind::METHOD,
    SymbolKind::PROPERTY,
    SymbolKind::FIELD,
    SymbolKind::CONSTRUCTOR,
    SymbolKind::ENUM,
    SymbolKind::INTERFACE,
    SymbolKind::FUNCTION,
    SymbolKind::VARIABLE,
    SymbolKind::CONSTANT,
    SymbolKind::STRING,
    SymbolKind::NUMBER,
    SymbolKind::BOOLEAN,
    SymbolKind::ARRAY,
    SymbolKind::OBJECT,
    SymbolKind::KEY,
    SymbolKind::NULL,
    SymbolKind::ENUM_MEMBER,
    SymbolKind::STRUCT,
    SymbolKind::EVENT,
    SymbolKind::OPERATOR,
    SymbolKind::TYPE_PARAMETER,
];

const COMPLETION_KINDS: [CompletionItemKind; 25] = [
    CompletionItemKind::TEXT,
    CompletionItemKind::METHOD,
    CompletionItemKind::FUNCTION,
    CompletionItemKind::CONSTRUCTOR,
    CompletionItemKind::FIELD,
    CompletionItemKind::VARIABLE,
    CompletionItemKind::CLASS,
    CompletionItemKind::INTERFACE,
    CompletionItemKind::MODULE,
    CompletionItemKind::PROPERTY,
    CompletionItemKind::UNIT,
    CompletionItemKind::VALUE,
    CompletionItemKind::ENUM,
    CompletionItemKind::KEYWORD,
    CompletionItemKind::SNIPPET,
    CompletionItemKind::COLOR,
    CompletionItemKind::FILE,
    CompletionItemKind::REFERENCE,
    CompletionItemKind::FOLDER,
    CompletionItemKind::ENUM_MEMBER,
    CompletionItemKind::CONSTANT,
    CompletionItemKind::STRUCT,
    CompletionItemKind::EVENT,
    CompletionItemKind::OPERATOR,
    CompletionItemKind::TYPE_PARAMETER,
];

/// What Quark tells a server of `kind` it can do.
pub(crate) fn client_capabilities(kind: ServerKind) -> ClientCapabilities {
    let markup = || Some(vec![MarkupKind::Markdown, MarkupKind::PlainText]);
    let symbol_kinds = || {
        Some(SymbolKindCapability {
            value_set: Some(SYMBOL_KINDS.to_vec()),
        })
    };
    let fixed = || {
        Some(DynamicRegistrationClientCapabilities {
            dynamic_registration: Some(false),
        })
    };
    let goto = || {
        Some(GotoCapability {
            dynamic_registration: Some(false),
            link_support: Some(true),
        })
    };

    let workspace = WorkspaceClientCapabilities {
        apply_edit: Some(true),
        workspace_edit: Some(WorkspaceEditClientCapabilities {
            document_changes: Some(true),
            resource_operations: Some(vec![
                ResourceOperationKind::Create,
                ResourceOperationKind::Rename,
                ResourceOperationKind::Delete,
            ]),
            ..Default::default()
        }),
        did_change_configuration: Some(DynamicRegistrationClientCapabilities {
            dynamic_registration: Some(true),
        }),
        did_change_watched_files: Some(DidChangeWatchedFilesClientCapabilities {
            dynamic_registration: Some(true),
            relative_pattern_support: Some(true),
        }),
        symbol: Some(WorkspaceSymbolClientCapabilities {
            dynamic_registration: Some(false),
            symbol_kind: symbol_kinds(),
            ..Default::default()
        }),
        execute_command: fixed(),
        workspace_folders: Some(true),
        configuration: Some(true),
        ..Default::default()
    };

    let text_document = TextDocumentClientCapabilities {
        synchronization: Some(TextDocumentSyncClientCapabilities {
            dynamic_registration: Some(false),
            will_save: Some(false),
            will_save_wait_until: Some(false),
            did_save: Some(true),
        }),
        completion: Some(CompletionClientCapabilities {
            dynamic_registration: Some(false),
            completion_item: Some(CompletionItemCapability {
                snippet_support: Some(true),
                documentation_format: markup(),
                deprecated_support: Some(true),
                tag_support: Some(TagSupport {
                    value_set: vec![CompletionItemTag::DEPRECATED],
                }),
                insert_replace_support: Some(true),
                resolve_support: Some(CompletionItemCapabilityResolveSupport {
                    properties: vec![
                        "documentation".into(),
                        "detail".into(),
                        "additionalTextEdits".into(),
                    ],
                }),
                label_details_support: Some(true),
                ..Default::default()
            }),
            completion_item_kind: Some(CompletionItemKindCapability {
                value_set: Some(COMPLETION_KINDS.to_vec()),
            }),
            context_support: Some(true),
            ..Default::default()
        }),
        hover: Some(HoverClientCapabilities {
            dynamic_registration: Some(false),
            content_format: markup(),
        }),
        signature_help: Some(SignatureHelpClientCapabilities {
            dynamic_registration: Some(false),
            signature_information: Some(SignatureInformationSettings {
                documentation_format: markup(),
                parameter_information: Some(ParameterInformationSettings {
                    label_offset_support: Some(true),
                }),
                active_parameter_support: Some(true),
            }),
            context_support: Some(false),
        }),
        references: fixed(),
        document_symbol: Some(DocumentSymbolClientCapabilities {
            dynamic_registration: Some(false),
            symbol_kind: symbol_kinds(),
            hierarchical_document_symbol_support: Some(true),
            tag_support: None,
        }),
        formatting: fixed(),
        definition: goto(),
        type_definition: goto(),
        implementation: goto(),
        code_action: Some(CodeActionClientCapabilities {
            dynamic_registration: Some(false),
            code_action_literal_support: Some(CodeActionLiteralSupport {
                code_action_kind: CodeActionKindLiteralSupport {
                    value_set: [
                        "",
                        "quickfix",
                        "refactor",
                        "refactor.extract",
                        "refactor.inline",
                        "refactor.rewrite",
                        "source",
                        "source.organizeImports",
                        "source.fixAll",
                    ]
                    .map(String::from)
                    .to_vec(),
                },
            }),
            is_preferred_support: Some(true),
            disabled_support: Some(false),
            data_support: Some(true),
            resolve_support: Some(CodeActionCapabilityResolveSupport {
                properties: vec!["edit".into()],
            }),
            honors_change_annotations: Some(false),
        }),
        rename: Some(RenameClientCapabilities {
            dynamic_registration: Some(false),
            prepare_support: Some(true),
            prepare_support_default_behavior: Some(PrepareSupportDefaultBehavior::IDENTIFIER),
            honors_change_annotations: Some(false),
        }),
        publish_diagnostics: Some(PublishDiagnosticsClientCapabilities {
            related_information: Some(true),
            tag_support: Some(TagSupport {
                value_set: vec![DiagnosticTag::UNNECESSARY, DiagnosticTag::DEPRECATED],
            }),
            version_support: Some(true),
            code_description_support: Some(true),
            data_support: Some(true),
        }),
        semantic_tokens: Some(SemanticTokensClientCapabilities {
            dynamic_registration: Some(false),
            requests: SemanticTokensClientCapabilitiesRequests {
                range: Some(false),
                full: Some(SemanticTokensFullOptions::Bool(true)),
            },
            token_types: vec![
                SemanticTokenType::NAMESPACE,
                SemanticTokenType::TYPE,
                SemanticTokenType::CLASS,
                SemanticTokenType::ENUM,
                SemanticTokenType::INTERFACE,
                SemanticTokenType::STRUCT,
                SemanticTokenType::TYPE_PARAMETER,
                SemanticTokenType::PARAMETER,
                SemanticTokenType::VARIABLE,
                SemanticTokenType::PROPERTY,
                SemanticTokenType::ENUM_MEMBER,
                SemanticTokenType::EVENT,
                SemanticTokenType::FUNCTION,
                SemanticTokenType::METHOD,
                SemanticTokenType::MACRO,
                SemanticTokenType::KEYWORD,
                SemanticTokenType::MODIFIER,
                SemanticTokenType::COMMENT,
                SemanticTokenType::STRING,
                SemanticTokenType::NUMBER,
                SemanticTokenType::REGEXP,
                SemanticTokenType::OPERATOR,
                SemanticTokenType::DECORATOR,
            ],
            token_modifiers: vec![
                SemanticTokenModifier::DECLARATION,
                SemanticTokenModifier::DEFINITION,
                SemanticTokenModifier::READONLY,
                SemanticTokenModifier::STATIC,
                SemanticTokenModifier::DEPRECATED,
                SemanticTokenModifier::ABSTRACT,
                SemanticTokenModifier::ASYNC,
                SemanticTokenModifier::MODIFICATION,
                SemanticTokenModifier::DOCUMENTATION,
                SemanticTokenModifier::DEFAULT_LIBRARY,
            ],
            formats: vec![TokenFormat::RELATIVE],
            overlapping_token_support: Some(false),
            multiline_token_support: Some(false),
            server_cancel_support: Some(false),
            // Quark highlights lexically first; semantic tokens refine that.
            augments_syntax_tokens: Some(true),
        }),
        inlay_hint: Some(InlayHintClientCapabilities {
            dynamic_registration: Some(false),
            resolve_support: None,
        }),
        ..Default::default()
    };

    ClientCapabilities {
        workspace: Some(workspace),
        text_document: Some(text_document),
        window: Some(WindowClientCapabilities {
            work_done_progress: Some(true),
            ..Default::default()
        }),
        general: Some(GeneralClientCapabilities {
            position_encodings: Some(PositionEncoding::offered()),
            ..Default::default()
        }),
        // rust-analyzer's protocol extensions that this crate consumes.
        experimental: (kind == ServerKind::RustAnalyzer).then(|| {
            json!({
                "serverStatusNotification": true,
                "runnables": { "kinds": ["cargo"] },
            })
        }),
        ..Default::default()
    }
}

/// The parameters of the `initialize` request for `spec` in workspace `root`.
pub(crate) fn initialize_params(spec: &ServerSpec, root: Option<&Path>) -> Value {
    let root_uri = root
        .and_then(|root| uri::path_to_uri(&root.to_string_lossy()))
        .and_then(|root| uri::lsp_uri(&root));
    let folder = root_uri.clone().map(|uri| WorkspaceFolder {
        uri,
        name: root
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "workspace".into()),
    });
    // `rootPath` and `rootUri` are deprecated in favour of workspace
    // folders, but older servers read nothing else.
    #[allow(deprecated)]
    let params = InitializeParams {
        process_id: Some(std::process::id()),
        root_path: root.map(|root| root.to_string_lossy().into_owned()),
        root_uri,
        initialization_options: (!spec.initialization_options.is_null())
            .then(|| spec.initialization_options.clone()),
        capabilities: client_capabilities(spec.kind),
        trace: None,
        workspace_folders: folder.map(|folder| vec![folder]),
        client_info: Some(ClientInfo {
            name: "Quark".into(),
            version: Some(env!("CARGO_PKG_VERSION").into()),
        }),
        locale: None,
        work_done_progress_params: Default::default(),
    };
    // Plain data: serialisation cannot fail.
    serde_json::to_value(params).unwrap_or(Value::Null)
}

/// How a server wants document changes delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SyncKind {
    /// It does not want them.
    #[default]
    None,
    /// The whole text after every change.
    Full,
    /// Just the changed ranges.
    Incremental,
}

impl SyncKind {
    fn from_value(value: Option<&Value>) -> SyncKind {
        match value.and_then(Value::as_i64) {
            Some(1) => SyncKind::Full,
            Some(2) => SyncKind::Incremental,
            _ => SyncKind::None,
        }
    }
}

/// The names behind the numbers of a semantic tokens answer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Legend {
    pub(crate) types: Vec<String>,
    pub(crate) modifiers: Vec<String>,
}

impl Legend {
    fn from_value(value: Option<&Value>) -> Legend {
        let strings = |key: &str| {
            value
                .and_then(|legend| legend.get(key))
                .map(string_list)
                .unwrap_or_default()
        };
        Legend {
            types: strings("tokenTypes"),
            modifiers: strings("tokenModifiers"),
        }
    }
}

/// What a server said it can do, reduced to what Quark asks of servers.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct ServerCaps {
    pub(crate) encoding: PositionEncoding,
    /// Whether the server wants `didOpen` and `didClose`.
    pub(crate) open_close: bool,
    pub(crate) change: SyncKind,
    /// `Some(include_text)` when the server wants `didSave`.
    pub(crate) save: Option<bool>,
    pub(crate) completion: bool,
    pub(crate) completion_resolve: bool,
    pub(crate) completion_triggers: Vec<String>,
    pub(crate) hover: bool,
    pub(crate) signature_help: bool,
    pub(crate) definition: bool,
    pub(crate) type_definition: bool,
    pub(crate) implementation: bool,
    pub(crate) references: bool,
    pub(crate) document_symbol: bool,
    pub(crate) workspace_symbol: bool,
    pub(crate) rename: bool,
    pub(crate) prepare_rename: bool,
    pub(crate) formatting: bool,
    pub(crate) code_action: bool,
    pub(crate) code_action_resolve: bool,
    pub(crate) inlay_hint: bool,
    /// The legend, when whole-document semantic tokens are available.
    pub(crate) semantic_tokens: Option<Arc<Legend>>,
    /// Commands the server executes on `workspace/executeCommand`.
    pub(crate) commands: Vec<String>,
    /// rust-analyzer's `experimental/runnables`.
    pub(crate) runnables: bool,
}

/// The value of a `*Provider` capability, unless it is absent, `null` or
/// `false`.
fn provider<'a>(capabilities: &'a Value, key: &str) -> Option<&'a Value> {
    capabilities
        .get(key)
        .filter(|value| !value.is_null() && value.as_bool() != Some(false))
}

fn flag(options: Option<&Value>, key: &str) -> bool {
    options
        .and_then(|options| options.get(key))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn string_list(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// `Some(include_text)` for a `save` capability or registration option.
fn save_option(value: Option<&Value>) -> Option<bool> {
    match value? {
        Value::Bool(true) => Some(false),
        Value::Object(options) => Some(
            options
                .get("includeText")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
        _ => None,
    }
}

fn semantic_tokens(options: Option<&Value>) -> Option<Arc<Legend>> {
    let options = options?;
    let full = options.get("full")?;
    let supported = full.as_bool().unwrap_or(false) || full.is_object();
    supported.then(|| Arc::new(Legend::from_value(options.get("legend"))))
}

impl ServerCaps {
    /// Read the `capabilities` member of an `initialize` result.
    pub(crate) fn parse(capabilities: &Value) -> ServerCaps {
        let has = |key: &str| provider(capabilities, key).is_some();
        let mut caps = ServerCaps {
            encoding: PositionEncoding::from_capability(
                capabilities.get("positionEncoding").and_then(Value::as_str),
            ),
            hover: has("hoverProvider"),
            signature_help: has("signatureHelpProvider"),
            definition: has("definitionProvider"),
            type_definition: has("typeDefinitionProvider"),
            implementation: has("implementationProvider"),
            references: has("referencesProvider"),
            document_symbol: has("documentSymbolProvider"),
            workspace_symbol: has("workspaceSymbolProvider"),
            formatting: has("documentFormattingProvider"),
            inlay_hint: has("inlayHintProvider"),
            semantic_tokens: semantic_tokens(provider(capabilities, "semanticTokensProvider")),
            runnables: capabilities
                .get("experimental")
                .and_then(|experimental| experimental.get("runnables"))
                .is_some_and(|runnables| !runnables.is_null()),
            ..ServerCaps::default()
        };

        match capabilities.get("textDocumentSync") {
            // The short form: a bare kind implies open/close notifications
            // and plain save notifications, as in the reference client.
            Some(kind @ Value::Number(_)) => {
                caps.change = SyncKind::from_value(Some(kind));
                caps.open_close = caps.change != SyncKind::None;
                caps.save = caps.open_close.then_some(false);
            }
            Some(options @ Value::Object(_)) => {
                caps.open_close = flag(Some(options), "openClose");
                caps.change = SyncKind::from_value(options.get("change"));
                caps.save = save_option(options.get("save"));
            }
            _ => {}
        }

        caps.set_completion(provider(capabilities, "completionProvider"));
        caps.set_rename(provider(capabilities, "renameProvider"));
        caps.set_code_action(provider(capabilities, "codeActionProvider"));
        if let Some(options) = provider(capabilities, "executeCommandProvider") {
            caps.commands = options.get("commands").map(string_list).unwrap_or_default();
        }
        caps
    }

    fn set_completion(&mut self, options: Option<&Value>) {
        self.completion = options.is_some();
        self.completion_resolve = flag(options, "resolveProvider");
        self.completion_triggers = options
            .and_then(|options| options.get("triggerCharacters"))
            .map(string_list)
            .unwrap_or_default();
    }

    fn set_rename(&mut self, options: Option<&Value>) {
        self.rename = options.is_some();
        self.prepare_rename = flag(options, "prepareProvider");
    }

    fn set_code_action(&mut self, options: Option<&Value>) {
        self.code_action = options.is_some();
        self.code_action_resolve = flag(options, "resolveProvider");
    }

    /// Apply a `client/registerCapability` registration for `method`.
    /// Quark does not ask for dynamic registration of language features,
    /// but a server that registers one anyway is taken at its word.
    pub(crate) fn register(&mut self, method: &str, options: &Value) {
        let options = Some(options).filter(|options| options.is_object());
        match method {
            "textDocument/didOpen" | "textDocument/didClose" => self.open_close = true,
            "textDocument/didChange" => {
                self.change =
                    SyncKind::from_value(options.and_then(|options| options.get("syncKind")));
            }
            "textDocument/didSave" => self.save = Some(flag(options, "includeText")),
            "textDocument/completion" => self.set_completion(options.or(Some(&Value::Bool(true)))),
            "textDocument/hover" => self.hover = true,
            "textDocument/signatureHelp" => self.signature_help = true,
            "textDocument/definition" => self.definition = true,
            "textDocument/typeDefinition" => self.type_definition = true,
            "textDocument/implementation" => self.implementation = true,
            "textDocument/references" => self.references = true,
            "textDocument/documentSymbol" => self.document_symbol = true,
            "workspace/symbol" => self.workspace_symbol = true,
            "textDocument/rename" => self.set_rename(options.or(Some(&Value::Bool(true)))),
            "textDocument/formatting" => self.formatting = true,
            "textDocument/codeAction" => {
                self.set_code_action(options.or(Some(&Value::Bool(true))));
            }
            "textDocument/inlayHint" => self.inlay_hint = true,
            "textDocument/semanticTokens" => self.semantic_tokens = semantic_tokens(options),
            "workspace/executeCommand" => {
                let commands = options
                    .and_then(|options| options.get("commands"))
                    .map(string_list)
                    .unwrap_or_default();
                for command in commands {
                    if !self.commands.contains(&command) {
                        self.commands.push(command);
                    }
                }
            }
            _ => {}
        }
    }

    /// Undo [`ServerCaps::register`] for `method`.
    pub(crate) fn unregister(&mut self, method: &str) {
        match method {
            "textDocument/didOpen" | "textDocument/didClose" => self.open_close = false,
            "textDocument/didChange" => self.change = SyncKind::None,
            "textDocument/didSave" => self.save = None,
            "textDocument/completion" => self.set_completion(None),
            "textDocument/hover" => self.hover = false,
            "textDocument/signatureHelp" => self.signature_help = false,
            "textDocument/definition" => self.definition = false,
            "textDocument/typeDefinition" => self.type_definition = false,
            "textDocument/implementation" => self.implementation = false,
            "textDocument/references" => self.references = false,
            "textDocument/documentSymbol" => self.document_symbol = false,
            "workspace/symbol" => self.workspace_symbol = false,
            "textDocument/rename" => self.set_rename(None),
            "textDocument/formatting" => self.formatting = false,
            "textDocument/codeAction" => self.set_code_action(None),
            "textDocument/inlayHint" => self.inlay_hint = false,
            "textDocument/semanticTokens" => self.semantic_tokens = None,
            "workspace/executeCommand" => self.commands.clear(),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::servers::Slot;

    fn spec(kind: ServerKind, initialization_options: Value) -> ServerSpec {
        ServerSpec {
            slot: Slot::Rust,
            kind,
            name: "test".into(),
            program: "/bin/test".into(),
            args: Vec::new(),
            initialization_options,
            settings: json!({}),
            push_settings: false,
        }
    }

    #[test]
    fn the_client_announces_what_this_crate_implements() {
        let caps = serde_json::to_value(client_capabilities(ServerKind::Pyright)).unwrap();
        assert_eq!(
            caps["general"]["positionEncodings"],
            json!(["utf-8", "utf-32", "utf-16"])
        );
        assert_eq!(caps["window"]["workDoneProgress"], true);
        let workspace = &caps["workspace"];
        assert_eq!(workspace["applyEdit"], true);
        assert_eq!(workspace["configuration"], true);
        assert_eq!(workspace["workspaceFolders"], true);
        assert_eq!(workspace["workspaceEdit"]["documentChanges"], true);
        assert_eq!(
            workspace["workspaceEdit"]["resourceOperations"],
            json!(["create", "rename", "delete"])
        );
        assert_eq!(
            workspace["didChangeWatchedFiles"],
            json!({"dynamicRegistration": true, "relativePatternSupport": true})
        );
        let text = &caps["textDocument"];
        assert_eq!(text["synchronization"]["didSave"], true);
        let item = &text["completion"]["completionItem"];
        assert_eq!(item["snippetSupport"], true);
        assert_eq!(item["insertReplaceSupport"], true);
        assert_eq!(item["labelDetailsSupport"], true);
        assert_eq!(item["tagSupport"], json!({"valueSet": [1]}));
        assert_eq!(
            item["resolveSupport"]["properties"],
            json!(["documentation", "detail", "additionalTextEdits"])
        );
        assert_eq!(
            text["completion"]["completionItemKind"]["valueSet"],
            json!((1..=25).collect::<Vec<_>>())
        );
        assert_eq!(
            text["hover"]["contentFormat"],
            json!(["markdown", "plaintext"])
        );
        assert_eq!(
            text["signatureHelp"]["signatureInformation"]["parameterInformation"],
            json!({"labelOffsetSupport": true})
        );
        for goto in ["definition", "typeDefinition", "implementation"] {
            assert_eq!(text[goto]["linkSupport"], true, "{goto}");
        }
        assert_eq!(
            text["documentSymbol"]["hierarchicalDocumentSymbolSupport"],
            true
        );
        assert_eq!(
            text["documentSymbol"]["symbolKind"]["valueSet"],
            json!((1..=26).collect::<Vec<_>>())
        );
        assert_eq!(text["rename"]["prepareSupport"], true);
        assert_eq!(
            text["codeAction"]["resolveSupport"],
            json!({"properties": ["edit"]})
        );
        assert_eq!(text["codeAction"]["dataSupport"], true);
        assert!(
            text["codeAction"]["codeActionLiteralSupport"]["codeActionKind"]["valueSet"]
                .as_array()
                .unwrap()
                .contains(&json!("quickfix"))
        );
        assert_eq!(
            text["semanticTokens"]["requests"],
            json!({"range": false, "full": true})
        );
        assert_eq!(text["semanticTokens"]["formats"], json!(["relative"]));
        assert_eq!(
            text["publishDiagnostics"]["tagSupport"],
            json!({"valueSet": [1, 2]})
        );
        assert_eq!(text["publishDiagnostics"]["relatedInformation"], true);
        assert!(text.get("inlayHint").is_some());

        // Nothing is announced that has no code behind it.
        for absent in [
            "declaration",
            "documentHighlight",
            "codeLens",
            "documentLink",
            "colorProvider",
            "rangeFormatting",
            "onTypeFormatting",
            "foldingRange",
            "selectionRange",
            "callHierarchy",
            "typeHierarchy",
            "linkedEditingRange",
            "moniker",
            "inlineValue",
            "diagnostic",
        ] {
            assert!(text.get(absent).is_none(), "{absent} must not be announced");
        }
        assert!(caps.get("experimental").is_none());
        assert!(caps.get("notebookDocument").is_none());
        assert!(workspace.get("semanticTokens").is_none());
        assert!(workspace.get("inlayHint").is_none());
        assert!(workspace.get("fileOperations").is_none());
    }

    #[test]
    fn rust_analyzer_gets_its_extensions_announced() {
        let caps = serde_json::to_value(client_capabilities(ServerKind::RustAnalyzer)).unwrap();
        assert_eq!(
            caps["experimental"],
            json!({"serverStatusNotification": true, "runnables": {"kinds": ["cargo"]}})
        );
    }

    #[test]
    fn initialize_carries_the_workspace_and_the_options() {
        let root = if cfg!(windows) {
            Path::new(r"C:\work\my app")
        } else {
            Path::new("/work/my app")
        };
        let params = initialize_params(
            &spec(
                ServerKind::RustAnalyzer,
                json!({"check": {"command": "clippy"}}),
            ),
            Some(root),
        );
        let uri = if cfg!(windows) {
            "file:///c%3A/work/my%20app"
        } else {
            "file:///work/my%20app"
        };
        assert_eq!(params["processId"], std::process::id());
        assert_eq!(params["rootUri"], uri);
        assert_eq!(params["rootPath"], *root.to_string_lossy());
        assert_eq!(
            params["workspaceFolders"],
            json!([{"uri": uri, "name": "my app"}])
        );
        assert_eq!(
            params["initializationOptions"],
            json!({"check": {"command": "clippy"}})
        );
        assert_eq!(params["clientInfo"]["name"], "Quark");
        assert!(params["capabilities"]["textDocument"].is_object());

        // No workspace: the key is present and null, as the protocol asks.
        let params = initialize_params(&spec(ServerKind::Ty, Value::Null), None);
        assert!(params.as_object().unwrap().contains_key("rootUri"));
        assert!(params["rootUri"].is_null());
        assert!(params.get("workspaceFolders").is_none());
        assert!(params.get("initializationOptions").is_none());
    }

    /// Shaped like what rust-analyzer answers `initialize` with.
    fn rust_analyzer() -> Value {
        json!({
            "positionEncoding": "utf-8",
            "textDocumentSync": {"openClose": true, "change": 2, "save": {}},
            "selectionRangeProvider": true,
            "hoverProvider": true,
            "completionProvider": {
                "resolveProvider": true,
                "triggerCharacters": [":", ".", "'", "("],
                "completionItem": {"labelDetailsSupport": true}
            },
            "signatureHelpProvider": {"triggerCharacters": ["(", ",", "<"]},
            "definitionProvider": true,
            "typeDefinitionProvider": true,
            "implementationProvider": true,
            "referencesProvider": true,
            "documentSymbolProvider": true,
            "workspaceSymbolProvider": true,
            "codeActionProvider": {
                "codeActionKinds": ["", "quickfix", "refactor"],
                "resolveProvider": true
            },
            "codeLensProvider": {"resolveProvider": true},
            "documentFormattingProvider": true,
            "documentRangeFormattingProvider": false,
            "renameProvider": {"prepareProvider": true},
            "semanticTokensProvider": {
                "legend": {
                    "tokenTypes": ["comment", "keyword", "function", "macro"],
                    "tokenModifiers": ["declaration", "mutable"]
                },
                "range": true,
                "full": {"delta": true}
            },
            "inlayHintProvider": {"resolveProvider": true},
            "experimental": {"runnables": {"kinds": ["cargo"]}, "ssr": true}
        })
    }

    #[test]
    fn rust_analyzers_capabilities_are_understood() {
        let caps = ServerCaps::parse(&rust_analyzer());
        assert_eq!(caps.encoding, PositionEncoding::Utf8);
        assert!(caps.open_close);
        assert_eq!(caps.change, SyncKind::Incremental);
        assert_eq!(caps.save, Some(false));
        assert!(caps.completion && caps.completion_resolve);
        assert_eq!(caps.completion_triggers, [":", ".", "'", "("]);
        assert!(caps.hover && caps.signature_help && caps.definition);
        assert!(caps.type_definition && caps.implementation && caps.references);
        assert!(caps.document_symbol && caps.workspace_symbol && caps.formatting);
        assert!(caps.rename && caps.prepare_rename);
        assert!(caps.code_action && caps.code_action_resolve);
        assert!(caps.inlay_hint && caps.runnables);
        let legend = caps.semantic_tokens.unwrap();
        assert_eq!(legend.types, ["comment", "keyword", "function", "macro"]);
        assert_eq!(legend.modifiers, ["declaration", "mutable"]);
        assert!(caps.commands.is_empty());
    }

    #[test]
    fn pyrights_capabilities_are_understood() {
        let caps = ServerCaps::parse(&json!({
            "textDocumentSync": 2,
            "definitionProvider": {"workDoneProgress": true},
            "typeDefinitionProvider": {"workDoneProgress": true},
            "referencesProvider": {"workDoneProgress": true},
            "documentSymbolProvider": {"workDoneProgress": true},
            "workspaceSymbolProvider": {"workDoneProgress": true},
            "hoverProvider": {"workDoneProgress": true},
            "renameProvider": {"prepareProvider": true, "workDoneProgress": true},
            "completionProvider": {
                "triggerCharacters": [".", "[", "\"", "'"],
                "resolveProvider": true,
                "workDoneProgress": true
            },
            "signatureHelpProvider": {"triggerCharacters": ["(", ",", ")"]},
            "codeActionProvider": {"codeActionKinds": ["quickfix", "source.organizeImports"]},
            "executeCommandProvider": {"commands": ["pyright.createtypestub", "pyright.organizeimports"]},
            "callHierarchyProvider": true
        }));
        assert_eq!(caps.encoding, PositionEncoding::Utf16);
        assert!(caps.open_close);
        assert_eq!(caps.change, SyncKind::Incremental);
        assert_eq!(caps.save, Some(false));
        assert!(caps.definition && caps.type_definition && caps.references);
        assert!(!caps.implementation && !caps.formatting && !caps.inlay_hint);
        assert!(caps.rename && caps.prepare_rename);
        assert!(caps.code_action && !caps.code_action_resolve);
        assert!(caps.semantic_tokens.is_none());
        assert!(!caps.runnables);
        assert_eq!(
            caps.commands,
            ["pyright.createtypestub", "pyright.organizeimports"]
        );
    }

    #[test]
    fn sync_options_are_read_in_every_form() {
        let sync = |value: Value| {
            let caps = ServerCaps::parse(&json!({ "textDocumentSync": value }));
            (caps.open_close, caps.change, caps.save)
        };
        assert_eq!(sync(json!(1)), (true, SyncKind::Full, Some(false)));
        assert_eq!(sync(json!(0)), (false, SyncKind::None, None));
        assert_eq!(
            sync(json!({"openClose": true, "change": 1, "save": {"includeText": true}})),
            (true, SyncKind::Full, Some(true))
        );
        assert_eq!(
            sync(json!({"openClose": true, "change": 2, "save": true})),
            (true, SyncKind::Incremental, Some(false))
        );
        assert_eq!(
            sync(json!({"openClose": false, "save": false})),
            (false, SyncKind::None, None)
        );
        assert_eq!(sync(json!("weird")), (false, SyncKind::None, None));
        // Nothing announced at all: nothing is assumed.
        assert_eq!(ServerCaps::parse(&json!({})), ServerCaps::default());
        assert_eq!(ServerCaps::parse(&Value::Null), ServerCaps::default());
    }

    #[test]
    fn odd_values_do_not_break_the_rest() {
        let caps = ServerCaps::parse(&json!({
            "positionEncoding": 16,
            "hoverProvider": null,
            "definitionProvider": false,
            "referencesProvider": "yes",
            "completionProvider": {"triggerCharacters": [".", 5, null], "resolveProvider": "no"},
            "semanticTokensProvider": {"legend": {"tokenTypes": "none"}, "range": true},
            "executeCommandProvider": {"commands": "all"},
            "experimental": {"runnables": null},
            "textDocumentSync": {"change": 9}
        }));
        assert_eq!(caps.encoding, PositionEncoding::Utf16);
        assert!(!caps.hover && !caps.definition);
        assert!(caps.references);
        assert!(caps.completion && !caps.completion_resolve);
        assert_eq!(caps.completion_triggers, ["."]);
        // Range-only semantic tokens are of no use to a whole-document request.
        assert!(caps.semantic_tokens.is_none());
        assert!(caps.commands.is_empty());
        assert!(!caps.runnables);
        assert_eq!(caps.change, SyncKind::None);
    }

    #[test]
    fn dynamic_registrations_switch_features_on_and_off() {
        let mut caps = ServerCaps::default();
        caps.register("textDocument/formatting", &Value::Null);
        caps.register(
            "textDocument/completion",
            &json!({"resolveProvider": true, "triggerCharacters": ["."]}),
        );
        caps.register("textDocument/rename", &json!({"prepareProvider": true}));
        caps.register("textDocument/codeAction", &Value::Null);
        caps.register(
            "textDocument/semanticTokens",
            &json!({"legend": {"tokenTypes": ["type"], "tokenModifiers": []}, "full": true}),
        );
        caps.register("workspace/executeCommand", &json!({"commands": ["a", "b"]}));
        caps.register("workspace/executeCommand", &json!({"commands": ["b", "c"]}));
        caps.register("textDocument/didChange", &json!({"syncKind": 2}));
        caps.register("textDocument/didSave", &json!({"includeText": true}));
        caps.register("textDocument/didOpen", &Value::Null);
        caps.register("workspace/didChangeWatchedFiles", &json!({"watchers": []}));
        assert!(caps.formatting && caps.completion && caps.completion_resolve);
        assert!(caps.rename && caps.prepare_rename);
        assert!(caps.code_action && !caps.code_action_resolve);
        assert_eq!(caps.semantic_tokens.as_ref().unwrap().types, ["type"]);
        assert_eq!(caps.commands, ["a", "b", "c"]);
        assert_eq!(caps.change, SyncKind::Incremental);
        assert_eq!(caps.save, Some(true));
        assert!(caps.open_close);

        for method in [
            "textDocument/formatting",
            "textDocument/completion",
            "textDocument/rename",
            "textDocument/codeAction",
            "textDocument/semanticTokens",
            "workspace/executeCommand",
            "textDocument/didChange",
            "textDocument/didSave",
            "textDocument/didClose",
        ] {
            caps.unregister(method);
        }
        assert_eq!(caps, ServerCaps::default());
    }
}
