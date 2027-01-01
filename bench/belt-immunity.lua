-- Append to the bridge control.lua only in an isolated test mod directory.
-- Run Factorio --create on a fresh save, then --benchmark with --benchmark-ticks 120.
-- Check for BELT_TEST PASS. Repeat with the startup setting off in a fresh profile.

-- Test fixture only. Run in a disposable copy using --benchmark.
script.on_nth_tick(5, function(event)
  local surface=game.surfaces[1]
  if not storage.belt_fixture then
    storage.belt_fixture=event.tick
    storage.config.auto_respawn_ticks=10
    for _,x in ipairs{0,4} do
      for y=-12,3 do
        assert(surface.create_entity{name="fast-transport-belt",force="player",position={x+.5,y+.5},direction=defines.direction.north})
      end
    end
    storage.control_character=assert(surface.create_entity{name="character",force="player",position={4.5,.5}})
    A.spawn{id="test",position={.5,.5},no_starter_kit=true}
    storage.rpc.has_agents=true
    local c=storage.agents.test.entity
    assert(c.name=="fai-engineer")
    assert(c.teleport({.5,.5}))
    assert(A.status("test").belt_immunity==settings.startup["fai-agent-belt-immunity"].value)
    log("BELT_TEST start "..tostring(settings.startup["fai-agent-belt-immunity"].value))
  elseif event.tick==storage.belt_fixture+60 then
    local c=storage.agents.test.entity
    log("BELT_TEST y engineer="..c.position.y.." control="..storage.control_character.position.y)
    assert(storage.control_character.position.y<-.5)
    if settings.startup["fai-agent-belt-immunity"].value then assert(c.position.y==.5) else assert(c.position.y<-.5) end
    c.destroy()
  elseif event.tick==storage.belt_fixture+85 then
    local c=storage.agents.test.entity
    assert(c and c.valid and c.name=="fai-engineer")
    assert(storage.agents.test.respawns==1)
    c.destroy()
    A.spawn{id="test",position={.5,.5},no_starter_kit=true}
    assert(storage.agents.test.entity.name=="fai-engineer")
    log("BELT_TEST PASS spawn, movement, automatic and manual respawn")
  end
end)
