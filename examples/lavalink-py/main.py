import os

import discord
import lavalink
from discord import app_commands

HOST, PORT = os.getenv("RUSTLINK_ADDRESS", "localhost:2333").split(":")


class VoiceClient(discord.VoiceProtocol):
    def __init__(self, client, channel):
        super().__init__(client, channel)
        self.lavalink = client.lavalink

    async def on_voice_server_update(self, data):
        await self.lavalink.voice_update_handler({"t": "VOICE_SERVER_UPDATE", "d": data})

    async def on_voice_state_update(self, data):
        await self.lavalink.voice_update_handler({"t": "VOICE_STATE_UPDATE", "d": data})
        if data["channel_id"] is None:
            await self.close()

    async def connect(self, *, timeout, reconnect, self_deaf=True, self_mute=False):
        guild = self.channel.guild
        self.lavalink.player_manager.create(guild.id)
        await guild.change_voice_state(channel=self.channel, self_deaf=self_deaf, self_mute=self_mute)

    async def disconnect(self, *, force=False):
        await self.channel.guild.change_voice_state(channel=None)
        await self.close()

    async def close(self):
        await self.lavalink.player_manager.destroy(self.channel.guild.id)
        self.cleanup()


class Bot(discord.Client):
    def __init__(self):
        super().__init__(intents=discord.Intents(guilds=True, voice_states=True))
        self.tree = app_commands.CommandTree(self)

    async def setup_hook(self):
        self.lavalink = lavalink.Client(self.user.id)
        self.lavalink.add_node(HOST, int(PORT), os.environ["RUSTLINK_PASSWORD"], "eu", "rustlink")
        await self.tree.sync()


bot = Bot()


@bot.tree.command(description="Play a song or add it to the queue")
@app_commands.guild_only()
async def play(interaction: discord.Interaction, song: str):
    if not interaction.user.voice:
        await interaction.response.send_message("Join a voice channel first.")
        return
    await interaction.response.defer()

    query = song if song.startswith(("http://", "https://")) else f"ytmsearch:{song}"
    result = await bot.lavalink.get_tracks(query)
    if not result.tracks:
        await interaction.followup.send("Nothing found.")
        return
    if not interaction.guild.voice_client:
        await interaction.user.voice.channel.connect(cls=VoiceClient)

    player = bot.lavalink.player_manager.get(interaction.guild_id)
    is_playlist = result.load_type == lavalink.LoadType.PLAYLIST
    for track in result.tracks if is_playlist else result.tracks[:1]:
        player.add(track, requester=interaction.user.id)
    if not player.is_playing:
        await player.play()
    await interaction.followup.send(f"Added {result.tracks[0].title}")


@bot.tree.command(description="Stop and leave")
@app_commands.guild_only()
async def stop(interaction: discord.Interaction):
    if interaction.guild.voice_client:
        await interaction.guild.voice_client.disconnect(force=True)
    await interaction.response.send_message("Stopped.")


if __name__ == "__main__":
    bot.run(os.environ["DISCORD_TOKEN"])
