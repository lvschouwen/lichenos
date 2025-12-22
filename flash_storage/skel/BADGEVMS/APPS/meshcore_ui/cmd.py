import builtins, struct

class CMD:
  def send(command, data):
    data = b"<" + struct.pack("<HB", len(data) + 1, command) + data
    uart.write(data)
    CMD.recv()

  def recv():
    bracket = uart.read(1)
    if bracket == b">":
      length = struct.unpack("<H", uart.read(2))[0]
      data = uart.read(length)
      try:
        code = data[0]
        data = data[1:]
        if code == RESP_OK:
          p("OK")
        elif code == RESP_ERR:
          p("ERR")
        elif code == RESP_SELF_INFO:
          p("Self info:")
          fields = struct.unpack(f"<BBB32siiBBBBIIBB{length-58}s", data)
          (adv_type, tx_power_dbm, max_tx_power, public_key, adv_lat, adv_lon, multi_acks, advert_loc_policy,
            telemetry_modes, manual_add_contacts, radio_freq, radio_bw, radio_sf, radio_cr, name) = fields
          p(fields)
        elif code == RESP_DEVICE_INFO:
          p("Device info:")
          fields = struct.unpack("<BBBI12s40s20s", data)
          (firmware_ver, max_contacts_div_2, max_channels, ble_pin, firmware_build_date, manufacturer_model, semantic_version) = fields
          p(fields)
          
          ctx.max_channels = max_channels
          ctx.max_contacts = max_contacts_div_2*2
        elif code == RESP_CONTACTS_START:
          fields = struct.unpack("<I", data)
          p(f"Expecting {fields[0]} contacts...")
          for i in range(fields[0]+1):
            CMD.recv()
          p("Done with contacts")
        elif code == RESP_CONTACT:
          fields = struct.unpack("<32sBBb64s32sIiiI", data)
          contact = Contact(fields)
          if contact.adv_type == ADV_TYPE_CHAT:
            ctx.people.append(Contact(fields))
          else:
            ctx.contacts.append(Contact(fields))
        elif code == RESP_END_OF_CONTACTS:
          fields = struct.unpack("<I", data)
          p(f"Contacts lastmod: {fields[0]}")
        elif code == RESP_CHANNEL_INFO:
          fields = struct.unpack("<B32s16s", data)
          if fields[1][0] != 0:
            ctx.channels.append(Channel(fields))
        elif code == RESP_CHANNEL_MSG_RECV_V3:
          fields = struct.unpack(f"<B2sBBBI{length-11}s", data)
          message = ChannelMessage(fields)
          p(message)
          for channel in ctx.channels:
            if channel.index == message.channel_idx:
              channel.messages.append(message)
              if ctx.selected[ctx.screen] == channel:
                UI.draw()
              p(channel)
        elif code == PUSH_MSG_WAITING:
          CMD.send(CMD_SYNC_NEXT_MESSAGE, b"")
        elif code == RESP_NO_MORE_MESSAGES:
          p("No more messages")
        else:
          p(f"Got unknown thing {code} / 0x{code:02x} ({length} bytes):")
          hd(data)
      except IndexError as e:
        e("IndexError again?")
        e(e)
        hd(data)

builtins.CMD = CMD