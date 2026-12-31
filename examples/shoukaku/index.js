import { Client, Events, GatewayIntentBits } from 'discord.js'
import { Connectors, LoadType, Shoukaku } from 'shoukaku'

const { DISCORD_TOKEN, RUSTLINK_ADDRESS = 'localhost:2333', RUSTLINK_PASSWORD } = process.env

const client = new Client({ intents: [GatewayIntentBits.Guilds, GatewayIntentBits.GuildVoiceStates] })
const shoukaku = new Shoukaku(new Connectors.DiscordJS(client), [
  { name: 'rustlink', url: RUSTLINK_ADDRESS, auth: RUSTLINK_PASSWORD }
])

shoukaku.on('ready', (name) => console.log(`${name}: connected`))
shoukaku.on('error', (name, error) => console.error(`${name}: ${error.message}`))

client.once(Events.ClientReady, () =>
  client.application.commands.set([
    {
      name: 'play',
      description: 'Play a song',
      options: [{ name: 'song', description: 'Name or link', type: 3, required: true }]
    },
    { name: 'stop', description: 'Stop and leave' }
  ])
)

const firstTrack = (result) => {
  if (result?.loadType === LoadType.TRACK) return result.data
  if (result?.loadType === LoadType.PLAYLIST) return result.data.tracks[0]
  if (result?.loadType === LoadType.SEARCH) return result.data[0]
}

const play = async (interaction) => {
  const channelId = interaction.member.voice.channelId
  if (!channelId) return interaction.reply('Join a voice channel first.')
  await interaction.deferReply()

  const song = interaction.options.getString('song')
  const node = shoukaku.getIdealNode()
  if (!node) return interaction.editReply('The music server is offline.')
  const track = firstTrack(await node.rest.resolve(/^https?:/.test(song) ? song : `ytmsearch:${song}`))
  if (!track) return interaction.editReply('Nothing found.')

  const { guildId } = interaction
  const player =
    shoukaku.players.get(guildId) ??
    (await shoukaku.joinVoiceChannel({ guildId, channelId, shardId: interaction.guild.shardId, deaf: true }))
  await player.playTrack({ track: { encoded: track.encoded } })
  await interaction.editReply(`Playing ${track.info.title}`)
}

const stop = async (interaction) => {
  await shoukaku.leaveVoiceChannel(interaction.guildId)
  await interaction.reply('Stopped.')
}

client.on(Events.InteractionCreate, async (interaction) => {
  if (!interaction.isChatInputCommand() || !interaction.inCachedGuild()) return
  try {
    await (interaction.commandName === 'play' ? play(interaction) : stop(interaction))
  } catch (error) {
    console.error(error)
    const answer = 'Something went wrong.'
    await (interaction.deferred ? interaction.editReply(answer) : interaction.reply(answer))
  }
})

await client.login(DISCORD_TOKEN)
