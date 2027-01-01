-- Keep the player prototype untouched. Keep the same engineer name across
-- startup setting changes so changing the option never replaces a character.
local engineer = table.deepcopy(data.raw.character.character)
engineer.name = "fai-engineer"
engineer.localised_name = { "entity-name.character" }
engineer.hidden_in_factoriopedia = true
engineer.has_belt_immunity = settings.startup["fai-agent-belt-immunity"].value
data:extend({ engineer })
