import { Client, Events, GatewayIntentBits } from 'discord.js'
import { LavalinkManager } from 'lavalink-client'

const { DISCORD_TOKEN, RUSTLINK_ADDRESS = 'localhost:2333', RUSTLINK_PASSWORD } = process.env
const [host, port] = RUSTLINK_ADDRESS.split(':')

const client = new Client({ intents: [GatewayIntentBits.Guilds, GatewayIntentBits.GuildVoiceStates] })
const lavalink = new LavalinkManager({
  nodes: [{ id: 'rustlink', host, port: Number(port), authorization: RUSTLINK_PASSWORD }],
  sendToShard: (guildId, payload) => client.guilds.cache.get(guildId)?.shard.send(payload),
  playerOptions: { defaultSearchPlatform: 'ytmsearch' }
})

lavalink.nodeManager.on('connect', (node) => console.log(`${node.id}: connected`))
lavalink.nodeManager.on('error', (node, error) => console.error(`${node.id}: ${error.message}`))

client.on(Events.Raw, (data) => lavalink.sendRawData(data))

client.once(Events.ClientReady, async () => {
  await lavalink.init({ id: client.user.id, username: client.user.username })
  await client.application.commands.set([
    {
      name: 'play',
      description: 'Play a song or add it to the queue',
      options: [{ name: 'song', description: 'Name or link', type: 3, required: true }]
    },
    { name: 'skip', description: 'Play the next song' },
    { name: 'stop', description: 'Stop and leave' }
  ])
})

const commands = {
  async play(interaction) {
    const voiceChannelId = interaction.member.voice.channelId
    if (!voiceChannelId) return interaction.reply('Join a voice channel first.')
    await interaction.deferReply()

    const { guildId, channelId: textChannelId } = interaction
    const player =
      lavalink.getPlayer(guildId) ?? lavalink.createPlayer({ guildId, voiceChannelId, textChannelId, selfDeaf: true })
    if (!player.connected) await player.connect()

    const result = await player.search({ query: interaction.options.getString('song') }, interaction.user)
    const [track] = result.tracks
    if (!track) return interaction.editReply('Nothing found.')
    await player.queue.add(result.loadType === 'playlist' ? result.tracks : track)
    if (!player.playing) await player.play()
    await interaction.editReply(`Added ${track.info.title}`)
  },

  async skip(interaction) {
    const player = lavalink.getPlayer(interaction.guildId)
    if (!player) return interaction.reply('Nothing is playing.')
    await player.skip(0, false)
    await interaction.reply('Skipped.')
  },

  async stop(interaction) {
    await lavalink.getPlayer(interaction.guildId)?.destroy()
    await interaction.reply('Stopped.')
  }
}

client.on(Events.InteractionCreate, async (interaction) => {
  if (!interaction.isChatInputCommand() || !interaction.inCachedGuild()) return
  try {
    await commands[interaction.commandName](interaction)
  } catch (error) {
    console.error(error)
    const answer = 'Something went wrong.'
    await (interaction.deferred ? interaction.editReply(answer) : interaction.reply(answer))
  }
})

await client.login(DISCORD_TOKEN)
