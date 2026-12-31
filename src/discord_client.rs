use crate::{
    cache::Cache,
    config::Config,
    db::Database,
    matrix_client::{MatrixClient, MediaCaption},
};
use ruma::events::room::message::RoomMessageEventContent;
use serenity::{
    Client,
    all::{
        ChannelId, GuildId, MessageId, Reaction, ReactionType, StickerFormatType,
        UserId as DiscordUserId,
    },
    async_trait,
    client::{Context, EventHandler},
    model::{
        channel::Message,
        event::MessageUpdateEvent,
        gateway::Ready,
        guild::{Guild, Member},
    },
};
use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};
use std::{fmt::Write, hash::Hasher};
use twox_hash::XxHash32;

static ROLE_REGEX: OnceLock<regex::Regex> = OnceLock::new();
static CHANNEL_REGEX: OnceLock<regex::Regex> = OnceLock::new();
static EMOTE_REGEX: OnceLock<regex::Regex> = OnceLock::new();
static REPLY_REGEX: OnceLock<regex::Regex> = OnceLock::new();
static PLAIN_EMOTE_REGEX: OnceLock<regex::Regex> = OnceLock::new();

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct AttachmentInfo {
    pub url: String,
    pub filename: String,
    pub content_type: Option<String>,
    pub size: u32,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[allow(dead_code)]
pub struct DiscordHandler {
    matrix: Arc<MatrixClient>,
    db: Database,
    cache: Cache,
    config: Config,
}

impl DiscordHandler {
    pub const fn new(
        matrix: Arc<MatrixClient>,
        db: Database,
        cache: Cache,
        config: Config,
    ) -> Self {
        Self {
            matrix,
            db,
            cache,
            config,
        }
    }

    fn hash_webhook_name(s: &str) -> u64 {
        let mut hasher = XxHash32::with_seed(0);
        hasher.write(s.as_bytes());
        hasher.finish()
    }

    fn get_discriminator(user: &serenity::model::user::User) -> u16 {
        user.discriminator.map_or(0, std::num::NonZero::get)
    }

    fn resolve_display_name(user: &serenity::model::user::User, nick: Option<&str>) -> String {
        if let Some(n) = nick {
            return n.to_string();
        }
        if let Some(g) = &user.global_name {
            return g.to_string();
        }
        let discriminator = Self::get_discriminator(user);
        if discriminator == 0 {
            user.name.clone()
        } else {
            format!("{}#{:04}", user.name, discriminator)
        }
    }

    fn process_discord_message(&self, message: &Message) -> (String, HashMap<String, String>) {
        let mut content = message.content.clone();
        let mut emotes = HashMap::new();

        // Process user mentions
        for user in &message.mentions {
            let mention = format!("<@{}>", user.id);
            let mention_nick = format!("<@!{}>", user.id);
            let display_name = Self::resolve_display_name(user, None);
            content = content.replace(&mention, &format!("@{}", display_name));
            content = content.replace(&mention_nick, &format!("@{}", display_name));
        }

        // Process role mentions: <@&123456> -> @role-name
        let role_regex = ROLE_REGEX.get_or_init(|| regex::Regex::new(r"<@&(\d+)>").unwrap());
        for cap in role_regex.captures_iter(&message.content.clone()) {
            if let Some(role_id_match) = cap.get(1) {
                let role_id = role_id_match.as_str();

                // Try to get role name from cache
                if let Some(guild_id) = message.guild_id {
                    let guild_id_str = guild_id.to_string();
                    let role_name = self
                        .cache
                        .d_roles
                        .get(&guild_id_str)
                        .and_then(|guild_roles| guild_roles.get(role_id).cloned());

                    if let Some(name) = role_name {
                        content = content.replace(&cap[0], &format!("@{name}"));
                    } else {
                        content = content.replace(&cap[0], &format!("@role-{role_id}"));
                    }
                } else {
                    content = content.replace(&cap[0], "@deleted-role");
                }
            }
        }

        // Process channel mentions: <#123456> -> #channel-name
        let channel_regex = CHANNEL_REGEX.get_or_init(|| regex::Regex::new(r"<#(\d+)>").unwrap());
        for cap in channel_regex.captures_iter(&message.content.clone()) {
            if let Some(channel_id_match) = cap.get(1) {
                let channel_id = channel_id_match.as_str();

                // Try to get channel name from cache
                if let Some(guild_id) = message.guild_id {
                    let guild_id_str = guild_id.to_string();
                    let channel_name = self
                        .cache
                        .d_channels
                        .get(&guild_id_str)
                        .and_then(|guild_channels| guild_channels.get(channel_id).cloned());

                    if let Some(name) = channel_name {
                        content = content.replace(&cap[0], &format!("#{name}"));
                    } else {
                        content = content.replace(&cap[0], &format!("#channel-{channel_id}"));
                    }
                } else {
                    content = content.replace(&cap[0], "#deleted-channel");
                }
            }
        }

        // Process emotes: <:name:id> or <a:name:id>
        let emote_regex =
            EMOTE_REGEX.get_or_init(|| regex::Regex::new(r"<a?:(\w+):(\d+)>").unwrap());
        for cap in emote_regex.captures_iter(&message.content) {
            let name = cap.get(1).unwrap().as_str();
            let id = cap.get(2).unwrap().as_str();
            emotes.insert(name.to_string(), id.to_string());
        }
        content = emote_regex.replace_all(&content, ":$1:").to_string();

        // Note: Attachments are handled separately in process_attachments
        // Note: Stickers are handled separately in process_stickers

        (content, emotes)
    }

    fn process_attachments(message: &Message) -> Vec<AttachmentInfo> {
        message
            .attachments
            .iter()
            .map(|att| AttachmentInfo {
                url: att.url.clone(),
                filename: att.filename.clone(),
                content_type: att.content_type.clone(),
                size: att.size,
                width: att.width,
                height: att.height,
            })
            .collect()
    }

    fn process_stickers(message: &Message) -> Vec<String> {
        message
            .sticker_items
            .iter()
            .filter(|s| s.format_type != StickerFormatType::Lottie)
            .map(|s| format!("https://cdn.discordapp.com/stickers/{}.png", s.id))
            .collect()
    }

    fn process_embeds(message: &Message) -> String {
        if message.embeds.is_empty() {
            return String::new();
        }

        // Regular user accounts cannot attach custom embeds in Discord; any embeds
        // on their messages are auto-unfurled link previews (including "rich" embeds
        // generated for sites like X/Twitter).
        if !message.author.bot && message.webhook_id.is_none() {
            return String::new();
        }

        let mut embed_text = String::new();

        for embed in &message.embeds {
            if embed.kind.as_deref() != Some("rich") || embed.provider.is_some() {
                continue;
            }

            embed_text.push_str("\n\n---\n");

            if let Some(author) = &embed.author {
                let _ = writeln!(embed_text, "**{}**", author.name);
            }

            if let Some(title) = &embed.title {
                if let Some(url) = &embed.url {
                    let _ = writeln!(embed_text, "**[{title}]({url})**");
                } else {
                    let _ = writeln!(embed_text, "**{title}**");
                }
            }

            if let Some(description) = &embed.description {
                let _ = writeln!(embed_text, "{description}");
            }

            for field in &embed.fields {
                let _ = writeln!(embed_text, "\n**{}**\n{}", field.name, field.value);
            }

            if let Some(footer) = &embed.footer {
                let _ = write!(embed_text, "\n\n*{}*", footer.text);
            }

            if let Some(image) = &embed.image {
                let _ = write!(embed_text, "\n{}", image.url);
            }

            if let Some(thumbnail) = &embed.thumbnail {
                let _ = write!(embed_text, "\n{}", thumbnail.url);
            }
        }

        embed_text
    }

    async fn sync_profile(
        &self,
        user_id: DiscordUserId,
        display_name: &str,
        avatar_url: &str,
        hashed: Option<&str>,
    ) -> crate::error::Result<bool> {
        let mxid = self.matrix.matrixify_user(&user_id.to_string(), hashed);

        let Some(profile) = self.db.fetch_user(&mxid).await? else {
            return Ok(false);
        };

        let mut updated = false;

        // Update display name if changed
        if profile.username.as_deref() != Some(display_name) {
            match self.matrix.set_display_name(&mxid, display_name).await {
                Ok(()) => {
                    tracing::info!("Updated display name for {} to {}", mxid, display_name);
                    updated = true;
                }
                Err(e) => {
                    tracing::error!("Failed to update display name for {}: {}", mxid, e);
                }
            }
        }

        // Update avatar if changed
        if profile.avatar_url.as_deref() != Some(avatar_url) {
            match self.matrix.set_avatar(&mxid, avatar_url).await {
                Ok(()) => {
                    tracing::info!("Updated avatar for {}", mxid);
                    updated = true;
                }
                Err(e) => {
                    tracing::error!("Failed to update avatar for {}: {}", mxid, e);
                }
            }
        }

        if updated {
            tracing::debug!("Profile sync completed for {}", mxid);
        }

        Ok(updated)
    }

    async fn ensure_user_in_room(
        &self,
        _ctx: &Context,
        message: &Message,
        room_id: &str,
    ) -> crate::error::Result<String> {
        let hashed = if message.webhook_id.is_some() {
            Some(format!(
                "{:x}",
                Self::hash_webhook_name(&message.author.name)
            ))
        } else {
            None
        };

        let mxid = self
            .matrix
            .matrixify_user(&message.author.id.to_string(), hashed.as_deref());

        // Check if user exists in database
        let user_exists = self.db.fetch_user(&mxid).await?.is_some();
        let profile_updated: bool;

        if !user_exists {
            // Register the user
            tracing::info!("Registering new puppet user: {}", mxid);
            self.matrix.register_user(&mxid).await?;

            let display_name = Self::resolve_display_name(
                &message.author,
                message.member.as_ref().and_then(|m| m.nick.as_deref()),
            );

            self.matrix.set_display_name(&mxid, &display_name).await?;

            let avatar = message.author.face();
            if let Err(e) = self.matrix.set_avatar(&mxid, &avatar).await {
                tracing::warn!("Failed to set avatar for {}: {}", mxid, e);
            }
            profile_updated = true;
        } else {
            let display_name = Self::resolve_display_name(
                &message.author,
                message.member.as_ref().and_then(|m| m.nick.as_deref()),
            );
            let avatar = message.author.face();
            profile_updated = self
                .sync_profile(message.author.id, &display_name, &avatar, hashed.as_deref())
                .await
                .unwrap_or(false);
        }

        // Check if user is already in the room
        let is_in_room = self
            .matrix
            .is_user_in_room(room_id, &mxid)
            .await
            .unwrap_or(false);

        if is_in_room {
            tracing::debug!("User {} already in room {}", mxid, room_id);
            if profile_updated {
                tracing::debug!("Forcing room profile sync for {}", mxid);
                let _ = self.matrix.join_room(room_id, Some(&mxid)).await;
            }
        } else {
            // User not in room, invite and join
            if let Err(e) = self.matrix.send_invite(room_id, &mxid).await {
                tracing::debug!("Invite failed for {} (may already be invited): {}", mxid, e);
            }

            if let Err(e) = self.matrix.join_room(room_id, Some(&mxid)).await {
                tracing::debug!("Join failed for {} (may already be in room): {}", mxid, e);
            }
        }

        Ok(mxid)
    }

    async fn resolve_bridge(&self, channel_id: &str) -> Option<crate::db::BridgedRoom> {
        let room_id = self.resolve_room_id(channel_id).await?;
        self.db.get_bridge(&room_id).await.ok().flatten()
    }

    async fn resolve_room_id(&self, channel_id: &str) -> Option<String> {
        let room_alias = self.matrix.matrixify_room(channel_id);

        // Check cache first
        if let Some(room_id) = self.cache.m_rooms.get(&room_alias) {
            return Some(room_id);
        }

        match self.db.get_room_by_channel(channel_id).await {
            Ok(Some(room_id)) => {
                self.cache.m_rooms.insert(room_alias, room_id.clone());
                Some(room_id)
            }
            Ok(None) => {
                tracing::debug!(
                    "No Matrix room found in database for Discord channel {}",
                    channel_id
                );
                None
            }
            Err(e) => {
                tracing::error!(
                    "Database error resolving room for channel {}: {}",
                    channel_id,
                    e
                );
                None
            }
        }
    }

    fn is_bridge_webhook(&self, message: &Message) -> bool {
        if let Some(webhook_id) = message.webhook_id {
            for (_key, info) in &self.cache.d_webhooks {
                if info.id == webhook_id.to_string() {
                    return true;
                }
            }
        }
        false
    }

    async fn send_attachments_to_matrix(
        &self,
        room_id: &str,
        mxid: &str,
        attachments: Vec<AttachmentInfo>,
        first_caption: Option<&MediaCaption>,
        reply_to_event_id: Option<&str>,
    ) -> crate::error::Result<Vec<String>> {
        let mut event_ids = Vec::new();

        for (idx, attachment) in attachments.into_iter().enumerate() {
            let caption = if idx == 0 { first_caption } else { None };
            let reply_to = if idx == 0 { reply_to_event_id } else { None };

            match self
                .matrix
                .send_media(room_id, mxid, &attachment, caption, reply_to)
                .await
            {
                Ok(event_id) => {
                    tracing::info!(
                        "Sent attachment {} to Matrix as {}",
                        attachment.filename,
                        event_id
                    );
                    event_ids.push(event_id);
                }
                Err(e) => {
                    tracing::error!("Failed to send attachment {}: {}", attachment.filename, e);
                    // Continue with other attachments
                }
            }
        }

        Ok(event_ids)
    }

    fn strip_reply_fallback(body: &str) -> String {
        let mut result = String::new();
        let mut in_fallback = true;

        for line in body.lines() {
            if !line.starts_with("> ") {
                in_fallback = false;
            }
            if !in_fallback {
                if !result.is_empty() {
                    result.push('\n');
                }
                result.push_str(line);
            }
        }

        result.trim().to_string()
    }

    /// Strip <mx-reply>...</mx-reply> tags from formatted HTML body
    fn strip_reply_fallback_html(html: &str) -> String {
        // Use regex to strip <mx-reply>...</mx-reply> tags (with DOTALL flag)
        let regex =
            REPLY_REGEX.get_or_init(|| regex::Regex::new(r"(?s)<mx-reply>.*?</mx-reply>").unwrap());
        regex.replace_all(html, "").to_string()
    }

    async fn resolve_matrix_emojis(
        &self,
        room_id: &str,
        content: &str,
        discord_emotes: &HashMap<String, String>,
        mxid: Option<&str>,
    ) -> HashMap<String, String> {
        // Get Matrix room's custom emojis
        let room_emojis = self
            .matrix
            .get_room_emojis(room_id, mxid)
            .await
            .unwrap_or_default();

        // Build a map of matched emojis (name -> MXC URL)
        let mut matched_emojis = HashMap::new();

        for (emote_name, discord_id) in discord_emotes {
            // Check if Matrix room has a custom emoji with the same name
            if let Some(mxc_url) = room_emojis.get(emote_name) {
                // Found a match! Use the Matrix custom emoji
                matched_emojis.insert(emote_name.clone(), mxc_url.clone());
                tracing::debug!(
                    "Matched Discord emoji :{}: to Matrix emoji {}",
                    emote_name,
                    mxc_url
                );
            } else {
                // Upload the Discord emoji to Matrix
                let discord_url = format!("https://cdn.discordapp.com/emojis/{discord_id}.png");

                // Check if we've already uploaded this emoji
                let cached_mxc = self.cache.m_emotes.get(emote_name);

                if let Some(mxc) = cached_mxc {
                    matched_emojis.insert(emote_name.clone(), mxc);
                } else {
                    // Upload the Discord emoji to Matrix
                    match self.matrix.upload_from_url(&discord_url).await {
                        Ok(mxc_url) => {
                            self.cache
                                .m_emotes
                                .insert(emote_name.clone(), mxc_url.clone());
                            matched_emojis.insert(emote_name.clone(), mxc_url);
                            tracing::debug!(
                                "Uploaded Discord emoji :{}: to Matrix as {}",
                                emote_name,
                                matched_emojis.get(emote_name).unwrap()
                            );
                        }
                        Err(e) => {
                            tracing::warn!("Failed to upload Discord emoji {}: {}", emote_name, e);
                        }
                    }
                }
            }
        }

        let plain_emote_regex =
            PLAIN_EMOTE_REGEX.get_or_init(|| regex::Regex::new(r":([a-zA-Z0-9_-]+):").unwrap());
        for cap in plain_emote_regex.captures_iter(content) {
            let emote_name = cap.get(1).unwrap().as_str();

            if !matched_emojis.contains_key(emote_name)
                && let Some(mxc_url) = room_emojis.get(emote_name)
            {
                matched_emojis.insert(emote_name.to_string(), mxc_url.clone());
            }
        }

        matched_emojis
    }

    #[allow(clippy::too_many_lines)]
    async fn create_matrix_message_content_with_emojis(
        &self,
        room_id: &str,
        content: &str,
        discord_emotes: &HashMap<String, String>,
        reply_to_event_id: Option<String>,
        mxid: Option<&str>,
    ) -> RoomMessageEventContent {
        let matched_emojis = self
            .resolve_matrix_emojis(room_id, content, discord_emotes, mxid)
            .await;

        // Process markdown and emotes
        let (plain_body, formatted_body) =
            MatrixClient::process_for_matrix(content, &matched_emojis);

        if let Some(event_id) = reply_to_event_id {
            // Fetch the original event to strip fallbacks
            let (reply_sender, reply_body, reply_formatted) =
                match self.matrix.get_event(room_id, &event_id).await {
                    Ok(event) => {
                        let stripped_body = Self::strip_reply_fallback(&event.body);
                        let stripped_formatted = event.formatted_body.map_or_else(
                            || stripped_body.clone(),
                            |fb| Self::strip_reply_fallback_html(&fb),
                        );

                        (event.sender, stripped_body, stripped_formatted)
                    }
                    Err(e) => {
                        tracing::warn!("Failed to fetch event {} for reply: {}", event_id, e);
                        // Fallback to simple reply without content preview
                        ("unknown".to_string(), "...".to_string(), "...".to_string())
                    }
                };

            // Create the reply fallback for plain text
            let reply_fallback_plain = format!("> <{reply_sender}> {reply_body}\n\n{plain_body}");

            // Escape HTML for the content if it's plain text
            let escape_html = |s: &str| -> String {
                s.replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
                    .replace('"', "&quot;")
                    .replace('\'', "&#39;")
            };

            let reply_content_html = if formatted_body == plain_body {
                escape_html(&plain_body)
            } else {
                formatted_body.clone()
            };

            // Create the reply fallback for HTML
            let reply_fallback_html = format!(
                "<mx-reply><blockquote>\
                <a href=\"https://matrix.to/#/{room_id}/{event_id}\">In reply to</a> \
                <a href=\"https://matrix.to/#/{reply_sender}\">{reply_sender}</a>\
                <br />{reply_formatted}\
                </blockquote></mx-reply>{reply_content_html}"
            );

            let content =
                RoomMessageEventContent::text_html(reply_fallback_plain, reply_fallback_html);

            match serde_json::to_value(&content) {
                Ok(mut json) => {
                    json["m.relates_to"] = serde_json::json!({
                        "m.in_reply_to": {
                            "event_id": event_id
                        }
                    });

                    match serde_json::from_value(json) {
                        Ok(updated_content) => updated_content,
                        Err(e) => {
                            tracing::warn!("Failed to deserialize reply content: {}", e);
                            content
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("Failed to serialize content for reply: {}", e);
                    content
                }
            }
        } else if formatted_body == plain_body {
            RoomMessageEventContent::text_plain(&plain_body)
        } else {
            RoomMessageEventContent::text_html(&plain_body, formatted_body)
        }
    }
}

#[async_trait]
#[allow(clippy::too_many_lines)]
impl EventHandler for DiscordHandler {
    async fn ready(&self, _ctx: Context, ready: Ready) {
        tracing::info!("Discord bot connected as {}", ready.user.name);
    }

    async fn guild_create(&self, ctx: Context, guild: Guild, _is_new: Option<bool>) {
        tracing::info!("Guild available: {} ({})", guild.name, guild.id);

        let guild_id_str = guild.id.to_string();

        // Cache emotes
        match guild.id.emojis(&ctx.http).await {
            Ok(emojis) => {
                let emote_count = emojis.len();
                for emoji in emojis {
                    let emote_str = if emoji.animated {
                        format!("<a:{}:{}>", emoji.name, emoji.id)
                    } else {
                        format!("<:{}:{}>", emoji.name, emoji.id)
                    };
                    self.cache.d_emotes.insert(emoji.name.clone(), emote_str);
                }
                tracing::info!("Cached {} emotes from guild {}", emote_count, guild.id);
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to fetch emojis via HTTP for guild {}: {}",
                    guild.id,
                    e
                );
            }
        }

        // Cache roles
        let role_count = guild.roles.len();
        let mut guild_roles = HashMap::new();
        for (role_id, role) in &guild.roles {
            guild_roles.insert(role_id.to_string(), role.name.clone());
        }
        self.cache.d_roles.insert(guild_id_str.clone(), guild_roles);
        tracing::debug!("Cached {} roles from guild {}", role_count, guild.id);

        // Cache channels
        let channel_count = guild.channels.len();
        let mut guild_channels = HashMap::new();
        for (channel_id, channel) in &guild.channels {
            guild_channels.insert(channel_id.to_string(), channel.name.clone());
        }
        self.cache
            .d_channels
            .insert(guild_id_str.clone(), guild_channels);
        tracing::debug!("Cached {} channels from guild {}", channel_count, guild.id);

        // Sync profiles for all members (async in background)
        let member_count = guild.members.len();

        tracing::info!(
            "Syncing profiles for {} members in guild {}",
            member_count,
            guild.id
        );

        for (user_id, member) in guild.members {
            let display_name = Self::resolve_display_name(&member.user, member.nick.as_deref());
            let avatar = member.user.face();

            if let Err(e) = self
                .sync_profile(user_id, &display_name, &avatar, None)
                .await
            {
                tracing::debug!("Failed to sync profile for {}: {}", user_id, e);
            }
        }

        tracing::info!("Completed profile sync for guild {}", guild.id);
    }

    async fn guild_delete(
        &self,
        _ctx: Context,
        incomplete: serenity::model::guild::UnavailableGuild,
        _full: Option<Guild>,
    ) {
        self.cache.remove_guild_data(&incomplete.id.to_string());
    }

    async fn guild_member_update(
        &self,
        _ctx: Context,
        _old_if_available: Option<Member>,
        new: Option<Member>,
        _event: serenity::model::event::GuildMemberUpdateEvent,
    ) {
        let Some(member) = new else { return };

        let display_name = Self::resolve_display_name(&member.user, member.nick.as_deref());
        let avatar = member.user.face();

        tracing::info!("Member profile updated: {}", display_name);

        if let Err(e) = self
            .sync_profile(member.user.id, &display_name, &avatar, None)
            .await
        {
            tracing::error!(
                "Failed to sync profile update for {}: {}",
                member.user.id,
                e
            );
        }
    }

    async fn message(&self, ctx: Context, message: Message) {
        // Ignore bot messages
        if message.author.bot {
            return;
        }

        // Ignore messages from our own webhooks to prevent loops
        if self.is_bridge_webhook(&message) {
            tracing::debug!("Ignoring message from bridge webhook");
            return;
        }

        let channel_id_str = message.channel_id.to_string();

        // Resolve Matrix room ID
        let Some(bridge) = self.resolve_bridge(&channel_id_str).await else {
            return;
        };
        if !bridge.d2m_enabled {
            return;
        }
        let room_id = bridge.room_id;

        // Ensure user exists and is in room
        let mxid = match self.ensure_user_in_room(&ctx, &message, &room_id).await {
            Ok(id) => id,
            Err(e) => {
                tracing::error!("Failed to ensure user in room: {}", e);
                return;
            }
        };

        // Process message content
        let (mut content, emotes) = self.process_discord_message(&message);

        // Add embeds to content
        let embed_text = Self::process_embeds(&message);
        if !embed_text.is_empty() {
            content.push_str(&embed_text);
        }

        let mut reply_to_event_id = None;

        if let Some(referenced) = &message.referenced_message {
            let ref_id_str = referenced.id.to_string();

            if let Some(matrix_id) = self.cache.d_messages.get(&ref_id_str) {
                reply_to_event_id = Some(matrix_id);
            } else {
                tracing::info!(
                    "Cache miss for Discord reply. Attempting MSC3030 time-travel search..."
                );

                if let Ok(Some(matrix_id)) = self
                    .matrix
                    .find_matrix_message_fallback(&room_id, &ref_id_str, &referenced.content)
                    .await
                {
                    tracing::info!(
                        "Time-travel search succeeded! Found Matrix ID: {}",
                        matrix_id
                    );

                    self.cache
                        .insert_message_mapping(matrix_id.clone(), ref_id_str);
                    reply_to_event_id = Some(matrix_id);
                } else {
                    tracing::warn!("Time-travel search failed to find matching Matrix message.");
                }
            }
        }

        let attachments = Self::process_attachments(&message);
        let has_text = !content.trim().is_empty();

        if has_text && attachments.len() == 1 {
            // Send text + single attachment together as a captioned Matrix media event (MSC2530)
            let matched_emojis = self
                .resolve_matrix_emojis(&room_id, &content, &emotes, Some(&mxid))
                .await;
            let (plain_body, formatted_body) =
                MatrixClient::process_for_matrix(&content, &matched_emojis);
            let caption = MediaCaption {
                formatted_body: (formatted_body != plain_body).then_some(formatted_body),
                body: plain_body,
            };

            match self
                .matrix
                .send_media(
                    &room_id,
                    &mxid,
                    &attachments[0],
                    Some(&caption),
                    reply_to_event_id.as_deref(),
                )
                .await
            {
                Ok(event_id) => {
                    tracing::info!(
                        "Forwarded Discord message {} with captioned attachment {} to Matrix event {}",
                        message.id,
                        attachments[0].filename,
                        event_id
                    );
                    self.cache
                        .insert_message_mapping(event_id, message.id.to_string());
                }
                Err(e) => {
                    tracing::error!(
                        "Failed to send captioned attachment {}: {}",
                        attachments[0].filename,
                        e
                    );
                    // Fall back to sending the text so the user's message isn't lost
                    let msg_content = self
                        .create_matrix_message_content_with_emojis(
                            &room_id,
                            &content,
                            &emotes,
                            reply_to_event_id,
                            Some(&mxid),
                        )
                        .await;
                    match self
                        .matrix
                        .send_message(&room_id, msg_content, Some(&mxid))
                        .await
                    {
                        Ok(event_id) => {
                            self.cache
                                .insert_message_mapping(event_id, message.id.to_string());
                        }
                        Err(err) => {
                            tracing::error!(
                                "Failed to send fallback text message to Matrix room {}: {}",
                                room_id,
                                err
                            );
                        }
                    }
                }
            }
        } else {
            let mut message_event_id = None;

            // Send text message if there's content
            if has_text {
                let msg_content = self
                    .create_matrix_message_content_with_emojis(
                        &room_id,
                        &content,
                        &emotes,
                        reply_to_event_id.clone(),
                        Some(&mxid),
                    )
                    .await;

                match self
                    .matrix
                    .send_message(&room_id, msg_content, Some(&mxid))
                    .await
                {
                    Ok(event_id) => {
                        tracing::info!(
                            "Forwarded Discord message {} to Matrix event {}",
                            message.id,
                            event_id
                        );
                        message_event_id = Some(event_id.clone());

                        self.cache
                            .insert_message_mapping(event_id, message.id.to_string());
                    }
                    Err(e) => {
                        tracing::error!("Failed to send message to Matrix room {}: {}", room_id, e);
                    }
                }
            }

            // Send attachments as separate messages
            if !attachments.is_empty() {
                let attachment_reply = if message_event_id.is_none() {
                    reply_to_event_id.as_deref()
                } else {
                    None
                };

                match self
                    .send_attachments_to_matrix(&room_id, &mxid, attachments, None, attachment_reply)
                    .await
                {
                    Ok(event_ids) => {
                        // Cache first attachment event ID if we don't have a text message
                        if message_event_id.is_none() && !event_ids.is_empty() {
                            self.cache
                                .insert_message_mapping(event_ids[0].clone(), message.id.to_string());
                        }
                    }
                    Err(e) => {
                        tracing::error!("Failed to send attachments: {}", e);
                    }
                }
            }
        }

        // Send stickers
        let stickers = Self::process_stickers(&message);
        for sticker_url in stickers {
            let sticker_name = sticker_url.split('/').next_back().unwrap_or("sticker.png");

            match self
                .matrix
                .send_sticker(&room_id, &mxid, &sticker_url, sticker_name)
                .await
            {
                Ok(event_id) => {
                    tracing::info!(
                        "Forwarded Discord message {} to Matrix event {}",
                        message.id,
                        event_id
                    );

                    self.cache
                        .insert_message_mapping(event_id, message.id.to_string());
                }
                Err(e) => {
                    tracing::error!("Failed to send sticker to Matrix: {}", e);
                }
            }
        }
    }

    async fn message_update(
        &self,
        _ctx: Context,
        old_if_available: Option<Message>,
        new: Option<Message>,
        _event: MessageUpdateEvent,
    ) {
        // We need the new message content
        let Some(new_msg) = new else {
            tracing::debug!("Message update without new content, ignoring");
            return;
        };

        // Ignore bot messages
        if new_msg.author.bot {
            return;
        }

        // Ignore our own webhooks
        if self.is_bridge_webhook(&new_msg) {
            return;
        }

        // Process the new content
        let (mut content, emotes) = self.process_discord_message(&new_msg);

        // Add embeds
        let embed_text = Self::process_embeds(&new_msg);
        if !embed_text.is_empty() {
            content.push_str(&embed_text);
        }

        // Ignore updates that don't change the bridged content (e.g. Discord
        // asynchronously attaching an unfurled link preview or pinning a message)
        if let Some(old_msg) = old_if_available {
            let (mut old_content, _) = self.process_discord_message(&old_msg);
            let old_embed_text = Self::process_embeds(&old_msg);
            if !old_embed_text.is_empty() {
                old_content.push_str(&old_embed_text);
            }
            if content == old_content {
                tracing::debug!(
                    "Ignoring Discord message update {} with unchanged content",
                    new_msg.id
                );
                return;
            }
        }

        let channel_id_str = new_msg.channel_id.to_string();

        // Check if channel is bridged
        let channels = match self.db.list_channels().await {
            Ok(ch) => ch,
            Err(e) => {
                tracing::error!("Failed to list channels: {}", e);
                return;
            }
        };

        if !channels.contains(&channel_id_str) {
            return;
        }

        let msg_id_str = new_msg.id.to_string();

        let matrix_event_id = if let Some(id) = self.cache.d_messages.get(&msg_id_str) {
            Some(id)
        } else if let Some(bridge) = self.resolve_bridge(&channel_id_str).await {
            tracing::info!("Cache miss for Discord edit. Attempting fallback...");
            if let Ok(Some(matrix_id)) = self
                .matrix
                .find_matrix_message_fallback(&bridge.room_id, &msg_id_str, &new_msg.content)
                .await
            {
                self.cache
                    .insert_message_mapping(matrix_id.clone(), msg_id_str.clone());
                Some(matrix_id)
            } else {
                None
            }
        } else {
            None
        };

        let Some(matrix_event_id) = matrix_event_id else {
            tracing::debug!(
                "No Matrix event found for Discord message edit {}",
                new_msg.id
            );
            return;
        };

        // Resolve room ID
        let Some(bridge) = self.resolve_bridge(&channel_id_str).await else {
            tracing::warn!("Could not resolve Matrix room for edit");
            return;
        };
        if !bridge.d2m_enabled {
            return;
        }
        let room_id = bridge.room_id;

        let mxid = self
            .matrix
            .matrixify_user(&new_msg.author.id.to_string(), None);

        let matched_emojis = self
            .resolve_matrix_emojis(&room_id, &content, &emotes, Some(&mxid))
            .await;

        let (plain_body, formatted_body) =
            MatrixClient::process_for_matrix(&content, &matched_emojis);

        if new_msg.attachments.len() == 1 {
            match self
                .matrix
                .send_media_caption_edit(
                    &room_id,
                    &matrix_event_id,
                    &plain_body,
                    &formatted_body,
                    Some(&mxid),
                )
                .await
            {
                Ok(Some(new_event_id)) => {
                    tracing::info!(
                        "Sent Matrix media caption edit {} for Discord message {}",
                        new_event_id,
                        new_msg.id
                    );
                    return;
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::error!("Failed to send media caption edit to Matrix: {}", e);
                    return;
                }
            }
        }

        let new_content = if formatted_body == plain_body {
            RoomMessageEventContent::text_plain(plain_body)
        } else {
            RoomMessageEventContent::text_html(plain_body, formatted_body)
        };

        match self
            .matrix
            .send_edit(&room_id, &matrix_event_id, new_content, Some(&mxid))
            .await
        {
            Ok(new_event_id) => {
                tracing::info!(
                    "Sent Matrix edit {} for Discord message {}",
                    new_event_id,
                    new_msg.id
                );
            }
            Err(e) => {
                tracing::error!("Failed to send edit to Matrix: {}", e);
            }
        }
    }

    async fn message_delete(
        &self,
        _ctx: Context,
        channel_id: ChannelId,
        deleted_message_id: MessageId,
        _guild_id: Option<GuildId>,
    ) {
        let channel_id_str = channel_id.to_string();

        // Check if channel is bridged
        let channels = match self.db.list_channels().await {
            Ok(ch) => ch,
            Err(e) => {
                tracing::error!("Failed to list channels: {}", e);
                return;
            }
        };

        if !channels.contains(&channel_id_str) {
            return;
        }

        let matrix_event_id = self.cache.d_messages.get(&deleted_message_id.to_string());

        let Some(matrix_event_id) = matrix_event_id else {
            tracing::debug!(
                "No Matrix event found for Discord message deletion {}",
                deleted_message_id
            );
            return;
        };

        // Resolve room ID
        let Some(bridge) = self.resolve_bridge(&channel_id_str).await else {
            tracing::warn!("Could not resolve Matrix room for deletion");
            return;
        };

        if !bridge.d2m_enabled {
            return;
        }

        let is_webhook_message = if let Ok(ev) = self
            .matrix
            .get_event(&bridge.room_id, &matrix_event_id)
            .await
        {
            !ev.sender.starts_with("@_discord_")
        } else {
            tracing::debug!(
                "Failed to fetch event {}, assuming normal D->M deletion",
                matrix_event_id
            );
            false
        };

        if is_webhook_message && !bridge.d2m_mod_deletions {
            tracing::debug!("Ignoring D->M mod deletion");
            return;
        }

        let room_id = bridge.room_id;

        // Send redaction to Matrix
        match self
            .matrix
            .redact_event(&room_id, &matrix_event_id, None)
            .await
        {
            Ok(()) => {
                tracing::info!(
                    "Sent Matrix redaction for Discord message deletion {}",
                    deleted_message_id
                );

                self.cache.remove_message_mapping(
                    Some(&matrix_event_id),
                    Some(&deleted_message_id.to_string()),
                );
            }
            Err(e) => {
                tracing::error!("Failed to redact Matrix event {}: {}", matrix_event_id, e);
            }
        }
    }

    async fn reaction_add(&self, ctx: Context, reaction: Reaction) {
        let channel_id_str = reaction.channel_id.to_string();

        let channels = match self.db.list_channels().await {
            Ok(ch) => ch,
            Err(e) => {
                tracing::error!("Failed to list channels: {}", e);
                return;
            }
        };

        if !channels.contains(&channel_id_str) {
            return;
        }

        let msg_id_str = reaction.message_id.to_string();

        let matrix_event_id = if let Some(id) = self.cache.d_messages.get(&msg_id_str) {
            Some(id)
        } else if let Some(bridge) = self.resolve_bridge(&channel_id_str).await {
            tracing::info!(
                "Cache miss for Discord reaction. Fetching message content for fallback..."
            );

            if let Ok(msg) = ctx
                .http
                .get_message(reaction.channel_id, reaction.message_id)
                .await
            {
                if let Ok(Some(matrix_id)) = self
                    .matrix
                    .find_matrix_message_fallback(&bridge.room_id, &msg_id_str, &msg.content)
                    .await
                {
                    self.cache
                        .insert_message_mapping(matrix_id.clone(), msg_id_str.clone());
                    Some(matrix_id)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let Some(matrix_event_id) = matrix_event_id else {
            tracing::debug!(
                "No Matrix event found for Discord reaction on message {}",
                reaction.message_id
            );
            return;
        };

        let Some(bridge) = self.resolve_bridge(&channel_id_str).await else {
            tracing::warn!("Could not resolve Matrix room for reaction");
            return;
        };
        if !bridge.d2m_enabled {
            return;
        }
        let room_id = bridge.room_id;

        // Get the user who reacted
        let user = if let Some(uid) = reaction.user_id {
            match ctx.http.get_user(uid).await {
                Ok(u) => u,
                Err(e) => {
                    tracing::error!("Failed to get user {}: {}", uid, e);
                    return;
                }
            }
        } else {
            tracing::warn!("Reaction without user_id");
            return;
        };

        // Don't react for bots
        if user.bot {
            return;
        }

        let mxid = self.matrix.matrixify_user(&user.id.to_string(), None);

        let reaction_name = match &reaction.emoji {
            ReactionType::Unicode(emoji) => emoji.clone(),
            ReactionType::Custom { name, id, .. } => name
                .as_ref()
                .map_or_else(|| format!("custom_{id}"), std::clone::Clone::clone),
            _ => {
                tracing::debug!("Unknown reaction type");
                return;
            }
        };

        let matrix_reaction_key = match &reaction.emoji {
            ReactionType::Unicode(emoji) => emoji.clone(),
            ReactionType::Custom { animated, id, name } => {
                let emote_name = name
                    .as_ref()
                    .map_or_else(|| format!("custom_{id}"), std::clone::Clone::clone);

                let mut mxc = if let Ok(room_emojis) =
                    self.matrix.get_room_emojis(&room_id, Some(&mxid)).await
                    && let Some(url) = room_emojis.get(&emote_name)
                {
                    Some(url.clone())
                } else {
                    None
                };

                if mxc.is_none()
                    && let Some(url) = self.cache.m_emotes.get(&emote_name)
                {
                    mxc = Some(url);
                }

                if mxc.is_none() {
                    let ext = if *animated { "gif" } else { "png" };
                    let discord_url = format!("https://cdn.discordapp.com/emojis/{id}.{ext}");

                    if let Ok(url) = self.matrix.upload_from_url(&discord_url).await {
                        self.cache.m_emotes.insert(emote_name.clone(), url.clone());
                        mxc = Some(url);
                    } else {
                        tracing::warn!(
                            "Failed to upload Discord emoji for reaction: {}",
                            emote_name
                        );
                    }
                }

                mxc.unwrap_or(emote_name)
            }
            _ => return,
        };

        let shortcode = match &reaction.emoji {
            ReactionType::Custom { .. } => Some(reaction_name.as_str()),
            _ => None,
        };

        match self
            .matrix
            .send_reaction(
                &room_id,
                &matrix_event_id,
                &matrix_reaction_key,
                &mxid,
                shortcode,
            )
            .await
        {
            Ok(reaction_event_id) => {
                tracing::info!(
                    "Sent Matrix reaction {} for Discord reaction",
                    reaction_event_id
                );

                let cache_key = format!("{}:{}:{}", reaction.message_id, user.id, reaction_name);
                self.cache.d_messages.insert(cache_key, reaction_event_id);
            }
            Err(e) => {
                tracing::error!("Failed to send reaction to Matrix: {}", e);
            }
        }
    }

    async fn reaction_remove(&self, ctx: Context, reaction: Reaction) {
        let channel_id_str = reaction.channel_id.to_string();

        let channels = match self.db.list_channels().await {
            Ok(ch) => ch,
            Err(e) => {
                tracing::error!("Failed to list channels: {}", e);
                return;
            }
        };

        if !channels.contains(&channel_id_str) {
            return;
        }

        let Some(bridge) = self.resolve_bridge(&channel_id_str).await else {
            tracing::warn!("Could not resolve Matrix room for reaction removal");
            return;
        };
        if !bridge.d2m_enabled {
            return;
        }
        let room_id = bridge.room_id;

        let user = if let Some(uid) = reaction.user_id {
            match ctx.http.get_user(uid).await {
                Ok(u) => u,
                Err(e) => {
                    tracing::error!("Failed to get user {}: {}", uid, e);
                    return;
                }
            }
        } else {
            tracing::warn!("Reaction removal without user_id");
            return;
        };

        if user.bot {
            return;
        }

        let reaction_key = match &reaction.emoji {
            ReactionType::Unicode(emoji) => emoji.clone(),
            ReactionType::Custom { name, id, .. } => name
                .as_ref()
                .map_or_else(|| format!("custom_{id}"), std::clone::Clone::clone),
            _ => return,
        };

        // Find the reaction event ID from cache
        let cache_key = format!("{}:{}:{}", reaction.message_id, user.id, reaction_key);
        let mut reaction_event_id = self.cache.d_messages.get(&cache_key);

        if reaction_event_id.is_none() {
            tracing::info!(
                "Cache miss for reaction removal. Initiating two-step fallback sequence..."
            );

            let msg_id_str = reaction.message_id.to_string();
            let mut matrix_msg_id = self.cache.d_messages.get(&msg_id_str);

            if matrix_msg_id.is_none()
                && let Ok(msg) = ctx
                    .http
                    .get_message(reaction.channel_id, reaction.message_id)
                    .await
                && let Ok(Some(found_msg_id)) = self
                    .matrix
                    .find_matrix_message_fallback(&room_id, &msg_id_str, &msg.content)
                    .await
            {
                self.cache
                    .insert_message_mapping(found_msg_id.clone(), msg_id_str.clone());
                matrix_msg_id = Some(found_msg_id);
            }

            if let Some(parent_msg_id) = matrix_msg_id {
                let mxid = self.matrix.matrixify_user(&user.id.to_string(), None);

                match self
                    .matrix
                    .get_user_reaction_event_id(&room_id, &parent_msg_id, &mxid, &reaction_key)
                    .await
                {
                    Ok(Some(found_reaction_id)) => {
                        tracing::info!(
                            "Fallback succeeded! Found reaction event ID: {}",
                            found_reaction_id
                        );
                        self.cache
                            .d_messages
                            .insert(cache_key.clone(), found_reaction_id.clone());
                        reaction_event_id = Some(found_reaction_id);
                    }
                    Ok(None) => tracing::debug!("Reaction not found in Matrix relations."),
                    Err(e) => tracing::warn!("Failed to query Matrix relations: {}", e),
                }
            } else {
                tracing::warn!("Could not resolve parent message for reaction removal fallback.");
            }
        }

        if let Some(event_id) = reaction_event_id {
            match self.matrix.redact_event(&room_id, &event_id, None).await {
                Ok(()) => {
                    tracing::info!("Redacted Matrix reaction {}", event_id);
                    self.cache.d_messages.invalidate(&cache_key);
                }
                Err(e) => {
                    tracing::error!("Failed to redact reaction: {}", e);
                }
            }
        } else {
            tracing::debug!("No Matrix reaction event found for removal");
        }
    }

    async fn typing_start(&self, _ctx: Context, typing: serenity::model::event::TypingStartEvent) {
        let channel_id_str = typing.channel_id.to_string();

        // Check if channel is bridged
        let channels = match self.db.list_channels().await {
            Ok(ch) => ch,
            Err(e) => {
                tracing::error!("Failed to list channels: {}", e);
                return;
            }
        };

        if !channels.contains(&channel_id_str) {
            return;
        }

        // Resolve room ID
        let Some(bridge) = self.resolve_bridge(&channel_id_str).await else {
            return;
        };
        if !bridge.d2m_enabled || !bridge.d2m_typing {
            return;
        }
        let room_id = bridge.room_id;

        let mxid = self
            .matrix
            .matrixify_user(&typing.user_id.to_string(), None);

        // Send typing notification
        if let Err(e) = self.matrix.send_typing(&room_id, &mxid, 8000).await {
            tracing::debug!("Failed to send typing notification: {}", e);
        }
    }
}

pub async fn create_discord_client(
    token: String,
    matrix: Arc<MatrixClient>,
    db: Database,
    cache: Cache,
    config: Config,
) -> anyhow::Result<Client> {
    let intents = serenity::model::gateway::GatewayIntents::GUILDS
        | serenity::model::gateway::GatewayIntents::GUILD_MESSAGES
        | serenity::model::gateway::GatewayIntents::GUILD_MEMBERS
        | serenity::model::gateway::GatewayIntents::MESSAGE_CONTENT
        | serenity::model::gateway::GatewayIntents::GUILD_EMOJIS_AND_STICKERS
        | serenity::model::gateway::GatewayIntents::GUILD_MESSAGE_TYPING
        | serenity::model::gateway::GatewayIntents::GUILD_MESSAGE_REACTIONS;

    let handler = DiscordHandler::new(matrix, db, cache, config);

    let client = Client::builder(&token, intents)
        .event_handler(handler)
        .await?;

    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serenity::model::channel::Embed;

    fn make_embed(json: serde_json::Value) -> Embed {
        serde_json::from_value(json).expect("valid embed JSON")
    }

    #[test]
    fn strips_unfurled_rich_embed_from_user_message() {
        let mut msg = Message::default();
        msg.author.bot = false;
        msg.webhook_id = None;
        msg.content = "https://x.com/example/status/1234567890".to_string();
        msg.embeds = vec![make_embed(serde_json::json!({
            "type": "rich",
            "url": "https://x.com/example/status/1234567890",
            "author": { "name": "Example User (@example)" },
            "description": "Example User (@example) on X",
            "footer": { "text": "X" },
            "image": { "url": "https://example.com/media/image.webp" }
        }))];

        assert_eq!(DiscordHandler::process_embeds(&msg), "");
    }

    #[test]
    fn renders_custom_rich_embed_from_bot_message() {
        let mut msg = Message::default();
        msg.author.bot = true;
        msg.embeds = vec![make_embed(serde_json::json!({
            "type": "rich",
            "title": "Server Status",
            "description": "All systems operational"
        }))];

        let rendered = DiscordHandler::process_embeds(&msg);
        assert!(rendered.contains("**Server Status**"));
        assert!(rendered.contains("All systems operational"));
    }

    #[test]
    fn strips_provider_unfurled_embed_even_on_bot_message() {
        let mut msg = Message::default();
        msg.author.bot = true;
        msg.embeds = vec![make_embed(serde_json::json!({
            "type": "rich",
            "title": "Some Link",
            "provider": { "name": "Example" }
        }))];

        assert_eq!(DiscordHandler::process_embeds(&msg), "");
    }
}
