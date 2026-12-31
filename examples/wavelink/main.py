import os

import discord
import wavelink
from discord import app_commands

ADDRESS = os.getenv("RUSTLINK_ADDRESS", "localhost:2333")


class Bot(discord.Client):
    def __init__(self):
        super().__init__(intents=discord.Intents(guilds=True, voice_states=True))
        self.tree = app_commands.CommandTree(self)

    async def setup_hook(self):
        node = wavelink.Node(uri=f"http://{ADDRESS}", password=os.environ["RUSTLINK_PASSWORD"])
        await wavelink.Pool.connect(nodes=[node], client=self)
        await self.tree.sync()


bot = Bot()


@bot.tree.command(description="Play a song or add it to the queue")
@app_commands.guild_only()
async def play(interaction: discord.Interaction, song: str):
    if not interaction.user.voice:
        await interaction.response.send_message("Join a voice channel first.")
        return
    await interaction.response.defer()

    found = await wavelink.Playable.search(song, source=wavelink.TrackSource.YouTubeMusic)
    if not found:
        await interaction.followup.send("Nothing found.")
        return
    player = interaction.guild.voice_client
    if not player:
        player = await interaction.user.voice.channel.connect(cls=wavelink.Player, self_deaf=True)
        player.autoplay = wavelink.AutoPlayMode.partial

    await player.queue.put_wait(found if isinstance(found, wavelink.Playlist) else found[0])
    if not player.playing:
        await player.play(player.queue.get())
    await interaction.followup.send(f"Added {found[0].title}")


@bot.tree.command(description="Stop and leave")
@app_commands.guild_only()
async def stop(interaction: discord.Interaction):
    if interaction.guild.voice_client:
        await interaction.guild.voice_client.disconnect()
    await interaction.response.send_message("Stopped.")


if __name__ == "__main__":
    bot.run(os.environ["DISCORD_TOKEN"])
