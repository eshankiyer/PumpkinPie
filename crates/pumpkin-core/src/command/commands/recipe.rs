use crate::command::argument_builder::{ArgumentBuilder, argument, command, literal};
use crate::command::argument_types::entity::EntityArgumentType;
use crate::command::argument_types::identifier::IdentifierArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::errors::command_syntax_error::CommandSyntaxError;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::command::suggestion::provider::{SuggestionProvider, SuggestionProviderResult};
use crate::command::suggestion::suggestions::SuggestionsBuilder;
use crate::entity::EntityBase;
use pumpkin_data::translation;
use pumpkin_util::PermissionLvl;
use pumpkin_util::identifier::Identifier;
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use pumpkin_util::text::TextComponent;

const DESCRIPTION: &str = "Gives or takes player recipes.";
const PERMISSION: &str = "minecraft:command.recipe";

static ERROR_RECIPE_NOT_FOUND: CommandErrorType<1> =
    CommandErrorType::new(translation::java::RECIPE_NOTFOUND, "Unknown recipe: %s");
/// `RecipeCommand.ERROR_GIVE_FAILED` (`RecipeCommand.java`).
static ERROR_GIVE_FAILED: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_RECIPE_GIVE_FAILED,
    translation::java::COMMANDS_RECIPE_GIVE_FAILED,
);
/// `RecipeCommand.ERROR_TAKE_FAILED` (`RecipeCommand.java`).
static ERROR_TAKE_FAILED: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_RECIPE_TAKE_FAILED,
    translation::java::COMMANDS_RECIPE_TAKE_FAILED,
);

/// The recipes one `/recipe` run is about: every loaded recipe for `*`
/// (`RecipeManager.getRecipes`), otherwise the named one, which has to exist
/// (`ResourceKeyArgument.getRecipe`).
fn selected_recipes(
    context: &CommandContext,
    all: bool,
) -> Result<Vec<String>, CommandSyntaxError> {
    let mut recipes = context
        .source
        .server
        .as_ref()
        .map(|server| server.recipe_manager.get_recipe_ids())
        .unwrap_or_default();
    if all {
        return Ok(recipes);
    }

    let requested = context.get_argument::<Identifier>("recipe")?.to_string();
    // A plugin recipe without an id of its own is listed under its bare result item.
    recipes
        .retain(|id| *id == requested || requested.strip_prefix("minecraft:") == Some(id.as_str()));
    if recipes.is_empty() {
        return Err(ERROR_RECIPE_NOT_FOUND.create_without_context(TextComponent::text(requested)));
    }
    Ok(recipes)
}

struct RecipeSuggestionProvider;

impl SuggestionProvider for RecipeSuggestionProvider {
    fn suggest(
        &self,
        context: &CommandContext,
        mut builder: SuggestionsBuilder,
    ) -> SuggestionProviderResult {
        if let Some(server) = &context.source.server {
            let recipes = server.recipe_manager.get_recipe_ids();
            for id in recipes {
                builder = builder.suggest(id);
            }
        }
        builder.build()
    }
}

struct RecipeGiveExecutor {
    all: bool,
}

impl CommandExecutor for RecipeGiveExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let targets = EntityArgumentType::get_players(context, "targets")?;
        let recipes = selected_recipes(context, self.all)?;

        let mut success = 0;
        for player in &targets {
            // `/recipe give` is `ServerPlayer.awardRecipes`: the unlock has to enter the
            // player's book, or it is forgotten on reconnect. `award_recipes` also sends
            // the subset add packet, so sending a full-table add here as well would
            // overwrite the per-player set that was just established.
            success += player.award_recipes(recipes.iter().map(String::as_str));
        }
        if success == 0 {
            return Err(ERROR_GIVE_FAILED.create_without_context());
        }

        let recipe_count_str = recipes.len().to_string();
        if targets.len() == 1 {
            let msg = TextComponent::translate_cross(
                translation::java::COMMANDS_RECIPE_GIVE_SUCCESS_SINGLE,
                translation::java::COMMANDS_RECIPE_GIVE_SUCCESS_SINGLE,
                [
                    TextComponent::text(recipe_count_str),
                    targets[0].get_display_name(),
                ],
            );
            context.source.send_feedback(msg, true);
        } else {
            let msg = TextComponent::translate_cross(
                translation::java::COMMANDS_RECIPE_GIVE_SUCCESS_MULTIPLE,
                translation::java::COMMANDS_RECIPE_GIVE_SUCCESS_MULTIPLE,
                [
                    TextComponent::text(recipe_count_str),
                    TextComponent::text(targets.len().to_string()),
                ],
            );
            context.source.send_feedback(msg, true);
        }

        Ok(success as i32)
    }
}

struct RecipeTakeExecutor {
    all: bool,
}

impl CommandExecutor for RecipeTakeExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let targets = EntityArgumentType::get_players(context, "targets")?;
        let recipes = selected_recipes(context, self.all)?;

        let mut success = 0;
        for player in &targets {
            // `reset_recipes` sends the remove packet naming exactly the display ids it
            // dropped, which is what `ServerRecipeBook.removeRecipes` does. A full-table
            // add here would re-add everything it had just removed.
            success += player.reset_recipes(recipes.iter().map(String::as_str));
        }
        if success == 0 {
            return Err(ERROR_TAKE_FAILED.create_without_context());
        }

        let taken_count_str = recipes.len().to_string();
        if targets.len() == 1 {
            let msg = TextComponent::translate_cross(
                translation::java::COMMANDS_RECIPE_TAKE_SUCCESS_SINGLE,
                translation::java::COMMANDS_RECIPE_TAKE_SUCCESS_SINGLE,
                [
                    TextComponent::text(taken_count_str),
                    targets[0].get_display_name(),
                ],
            );
            context.source.send_feedback(msg, true);
        } else {
            let msg = TextComponent::translate_cross(
                translation::java::COMMANDS_RECIPE_TAKE_SUCCESS_MULTIPLE,
                translation::java::COMMANDS_RECIPE_TAKE_SUCCESS_MULTIPLE,
                [
                    TextComponent::text(taken_count_str),
                    TextComponent::text(targets.len().to_string()),
                ],
            );
            context.source.send_feedback(msg, true);
        }

        Ok(success as i32)
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    let builder = command("recipe", DESCRIPTION)
        .requires(PERMISSION)
        .then(
            literal("give").then(
                argument("targets", EntityArgumentType::Players)
                    .then(literal("*").executes(RecipeGiveExecutor { all: true }))
                    .then(
                        argument("recipe", IdentifierArgumentType)
                            .suggests(RecipeSuggestionProvider)
                            .executes(RecipeGiveExecutor { all: false }),
                    ),
            ),
        )
        .then(
            literal("take").then(
                argument("targets", EntityArgumentType::Players)
                    .then(literal("*").executes(RecipeTakeExecutor { all: true }))
                    .then(
                        argument("recipe", IdentifierArgumentType)
                            .suggests(RecipeSuggestionProvider)
                            .executes(RecipeTakeExecutor { all: false }),
                    ),
            ),
        );

    dispatcher.register(builder);
}
