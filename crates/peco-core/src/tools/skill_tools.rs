// ============================================================================
// Skill 工具 — ReadSkill, ListSkills, SaveSkill, DeleteSkill
// ============================================================================

use std::pin::Pin;
use std::sync::Arc;

use futures::Future;
use model_provider::ToolDefinition;
use serde::Deserialize;
use serde_json::json;

use super::deps::SkillProvider;
use super::{Content, StringError, ToolDyn, ToolError};
use crate::skills::SkillResourceFile;

pub struct ReadSkill {
    skill_registry: Arc<crate::skills::SkillRegister>,
}

impl ReadSkill {
    pub fn new(skill_registry: Arc<crate::skills::SkillRegister>) -> Self {
        Self { skill_registry }
    }
}

impl ToolDyn for ReadSkill {
    fn name(&self) -> String {
        "read_skill".to_string()
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "read_skill".to_string(),
            description: "Read the full description and instructions for a skill by its name. \
                Use this to get detailed information about what a skill does, what tools it is \
                allowed to use, and the complete procedure to follow. The response also includes \
                the skill's absolute directory path and a listing of its bundled resources \
                (scripts/, references/, assets/) so they can be run or read by path."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "The name of the skill to read (e.g., 'code-review')."
                    }
                },
                "required": ["name"]
            }),
        }
    }

    fn call<'a>(
        &'a self,
        args: String,
    ) -> Pin<Box<dyn Future<Output = Result<Content, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            #[derive(serde::Deserialize)]
            struct ReadSkillArgs {
                name: String,
            }

            let parsed: ReadSkillArgs =
                serde_json::from_str(&args).map_err(ToolError::JsonError)?;

            let name = parsed.name.trim();
            if name.is_empty() {
                return Err(ToolError::ToolCallError(Box::new(StringError(
                    "skill name is required and cannot be empty".into(),
                ))));
            }

            let skill = self.skill_registry.activate(name).map_err(|e| {
                ToolError::ToolCallError(format!("failed to read skill '{name}': {e}").into())
            })?;

            // Resolve an absolute directory so the agent can pass it as `cwd`
            // to the `shell` tool and run bundled scripts via relative paths.
            let root_dir =
                std::fs::canonicalize(&skill.root_dir).unwrap_or_else(|_| skill.root_dir.clone());

            let mut output = String::new();
            output.push_str(&format!("# Skill: {}\n\n", skill.frontmatter.name));
            output.push_str(&format!(
                "**Description**: {}\n\n",
                skill.frontmatter.description
            ));
            output.push_str(&format!(
                "**Allowed Tools**: {}\n",
                skill.frontmatter.allowed_tools.join(", ")
            ));
            if let Some(ref license) = skill.frontmatter.license {
                output.push_str(&format!("**License**: {license}\n"));
            }
            if let Some(ref compat) = skill.frontmatter.compatibility {
                output.push_str(&format!("**Compatibility**: {compat}\n"));
            }
            output.push_str(&format!("\n**Directory**: {}\n", root_dir.display()));

            let scripts = skill.list_scripts();
            let references = skill.list_references();
            let assets = skill.list_assets();
            if !scripts.is_empty() {
                output.push_str("\n**Scripts**:\n");
                for path in &scripts {
                    output.push_str(&format!("  - {}\n", path.display()));
                }
            }
            if !references.is_empty() {
                output.push_str("\n**References**:\n");
                for path in &references {
                    output.push_str(&format!("  - {}\n", path.display()));
                }
            }
            if !assets.is_empty() {
                output.push_str("\n**Assets**:\n");
                for path in &assets {
                    output.push_str(&format!("  - {}\n", path.display()));
                }
            }

            output.push_str("\n---\n\n");
            output.push_str(&skill.body);

            Ok(Content::Text(output))
        })
    }
}

// ── ListSkills ──────────────────────────────────────────────────────────────

pub struct ListSkills {
    skill_registry: Arc<crate::skills::SkillRegister>,
}

impl ListSkills {
    pub fn new(skill_registry: Arc<crate::skills::SkillRegister>) -> Self {
        Self { skill_registry }
    }
}

impl ToolDyn for ListSkills {
    fn name(&self) -> String {
        "list_skills".to_string()
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "list_skills".to_string(),
            description:
                "List all available skills in the workspace with their names and descriptions. \
                Use this to discover what skills exist before reading or modifying them."
                    .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
        }
    }

    fn call<'a>(
        &'a self,
        args: String,
    ) -> Pin<Box<dyn Future<Output = Result<Content, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            let _ = args;
            let metas = self.skill_registry.all_meta();
            let skills: Vec<_> = metas
                .iter()
                .map(|m| {
                    json!({
                        "name": m.name,
                        "description": m.description,
                    })
                })
                .collect();
            serde_json::to_string_pretty(&skills)
                .map_err(|e| ToolError::ToolCallError(Box::new(StringError(e.to_string()))))
                .map(Content::Text)
        })
    }
}

// ── SaveSkill ───────────────────────────────────────────────────────────────

pub struct SaveSkill {
    skill_provider: Arc<dyn SkillProvider>,
}

impl SaveSkill {
    pub fn new(skill_provider: Arc<dyn SkillProvider>) -> Self {
        Self { skill_provider }
    }
}

impl ToolDyn for SaveSkill {
    fn name(&self) -> String {
        "save_skill".to_string()
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "save_skill".to_string(),
            description: "Create or update a skill by writing its SKILL.md file. \
                The content must be a complete SKILL.md file with YAML frontmatter \
                (name, description, allowed-tools) followed by Markdown instructions.\n\
                \n\
                YAML indentation is structure: name, description and allowed-tools are all flat top-level keys at column 0, and none of them nests. If they are indented or grouped under a parent key, the file is rejected (name and description are required exactly at the top level); allowed-tools on its own would silently become empty.\n\
                \n\
                Required frontmatter fields:\n\
                  name: unique skill identifier (lowercase, no spaces)\n\
                  description: what the skill does and when to use it\n\
                \n\
                Optional fields: allowed-tools, license, compatibility.\n\
                \n\
                Optional: pass `files` to bundle Tier-3 resource files \
                (scripts, references, assets) alongside the SKILL.md. Each path must be \
                relative to the skill directory and start with `scripts/`, `references/`, \
                or `assets/`. Files under `scripts/` are written executable (0755) on Unix. \
                The SKILL.md body can then reference them by relative path and the agent \
                can run them with the `shell` tool using the skill directory as cwd.\n\
                \n\
                Example:\n\
                ---\n\
                name: \"code-review\"\n\
                description: \"Review code changes for bugs and style issues\"\n\
                allowed-tools: [\"shell\", \"fetch\"]\n\
                ---\n\
                # Code Review Skill\n\
                1. Read the code changes...\n\
                \n\
                Saving takes effect the next time the skill is read. A turn that has already read it keeps what it loaded."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Unique skill name (lowercase letters, digits, hyphens). 1-64 chars."
                    },
                    "content": {
                        "type": "string",
                        "description": "Complete SKILL.md content: YAML frontmatter + Markdown body."
                    },
                    "files": {
                        "type": "array",
                        "description": "Optional Tier-3 resource files written next to SKILL.md. Paths are relative to the skill directory and must start with 'scripts/', 'references/', or 'assets/'.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": {
                                    "type": "string",
                                    "description": "Path relative to the skill directory, e.g. 'scripts/run.py'."
                                },
                                "content": {
                                    "type": "string",
                                    "description": "Full UTF-8 content of the file."
                                }
                            },
                            "required": ["path", "content"]
                        }
                    }
                },
                "required": ["name", "content"]
            }),
        }
    }

    fn call<'a>(
        &'a self,
        args: String,
    ) -> Pin<Box<dyn Future<Output = Result<Content, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            #[derive(Deserialize)]
            struct SaveSkillArgs {
                name: String,
                content: String,
                #[serde(default)]
                files: Vec<SkillResourceFile>,
            }

            let parsed: SaveSkillArgs =
                serde_json::from_str(&args).map_err(ToolError::JsonError)?;

            let name = parsed.name.trim();
            if name.is_empty() {
                return Err(ToolError::ToolCallError(Box::new(StringError(
                    "skill name is required and cannot be empty".into(),
                ))));
            }
            if parsed.content.trim().is_empty() {
                return Err(ToolError::ToolCallError(Box::new(StringError(
                    "skill content is required and cannot be empty".into(),
                ))));
            }

            self.skill_provider
                .save_skill_bundle(name, &parsed.content, &parsed.files)
                .map_err(|e| {
                    ToolError::ToolCallError(Box::new(StringError(format!(
                        "failed to save skill '{name}': {e}"
                    ))))
                })?;

            let message = if parsed.files.is_empty() {
                format!("Skill '{name}' saved successfully.")
            } else {
                format!(
                    "Skill '{name}' saved successfully with {} resource file(s).",
                    parsed.files.len()
                )
            };
            Ok(Content::Text(message))
        })
    }
}

// ── DeleteSkill ─────────────────────────────────────────────────────────────

pub struct DeleteSkill {
    skill_provider: Arc<dyn SkillProvider>,
}

impl DeleteSkill {
    pub fn new(skill_provider: Arc<dyn SkillProvider>) -> Self {
        Self { skill_provider }
    }
}

impl ToolDyn for DeleteSkill {
    fn name(&self) -> String {
        "delete_skill".to_string()
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "delete_skill".to_string(),
            description: "Delete a skill and its SKILL.md file. This is irreversible. \
                All files in the skill directory will be permanently removed. \
                Requires explicit confirmation."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "The skill name to delete."
                    },
                    "confirm": {
                        "type": "boolean",
                        "description": "Must be explicitly set to true to confirm deletion."
                    }
                },
                "required": ["name", "confirm"]
            }),
        }
    }

    fn call<'a>(
        &'a self,
        args: String,
    ) -> Pin<Box<dyn Future<Output = Result<Content, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            #[derive(Deserialize)]
            struct DeleteSkillArgs {
                name: String,
                confirm: bool,
            }

            let parsed: DeleteSkillArgs =
                serde_json::from_str(&args).map_err(ToolError::JsonError)?;

            if !parsed.confirm {
                return Err(ToolError::ToolCallError(Box::new(StringError(
                    "Deletion not confirmed. Set 'confirm' to true to proceed.".into(),
                ))));
            }

            let name = parsed.name.trim();
            if name.is_empty() {
                return Err(ToolError::ToolCallError(Box::new(StringError(
                    "skill name is required and cannot be empty".into(),
                ))));
            }

            self.skill_provider.delete_skill(name).map_err(|e| {
                ToolError::ToolCallError(Box::new(StringError(format!(
                    "failed to delete skill '{name}': {e}"
                ))))
            })?;

            Ok(Content::Text(format!(
                "Skill '{name}' deleted successfully."
            )))
        })
    }
}
