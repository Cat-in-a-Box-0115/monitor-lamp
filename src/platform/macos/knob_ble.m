#import <CoreBluetooth/CoreBluetooth.h>

@interface DetentBLE : NSObject <CBCentralManagerDelegate, CBPeripheralDelegate>
@property(nonatomic, strong) dispatch_queue_t queue;
@property(nonatomic, strong) CBCentralManager *central;
@property(nonatomic, strong) CBPeripheral *peripheral;
@property(nonatomic, strong) CBUUID *serviceID;
@property(nonatomic, strong) CBUUID *rxID;
@property(nonatomic, strong) CBUUID *txID;
@property(nonatomic, strong) CBCharacteristic *rx;
@property(nonatomic, strong) CBCharacteristic *tx;
@property(nonatomic, strong) NSMutableDictionary<NSUUID *, CBPeripheral *> *devices;
@property(nonatomic, strong) NSMutableData *input;
@property(nonatomic, copy) NSString *failure;
@property(nonatomic) BOOL powered;
@property(nonatomic) BOOL ready;
@property(nonatomic) int writeResult;
@property(nonatomic) void *wake;
@property(nonatomic) void (*notify)(void *);
@property(nonatomic) void (*releaseWake)(void *);
@end

@implementation DetentBLE
- (void)dealloc {
    self.releaseWake(self.wake);
}

- (void)fail:(NSString *)reason {
    if (!self.failure) self.failure = reason;
    self.powered = NO;
    self.ready = NO;
    self.notify(self.wake);
}

- (void)centralManagerDidUpdateState:(CBCentralManager *)central {
    if (self.failure) return;
    switch (central.state) {
        case CBManagerStatePoweredOn: {
            self.powered = YES;
            NSArray<CBUUID *> *services = @[self.serviceID];
            for (CBPeripheral *device in [central retrieveConnectedPeripheralsWithServices:services]) {
                self.devices[device.identifier] = device;
            }
            [central scanForPeripheralsWithServices:services options:nil];
            self.notify(self.wake);
            break;
        }
        case CBManagerStateUnauthorized:
            [self fail:@"Allow Detent in Privacy & Security → Bluetooth."];
            break;
        case CBManagerStatePoweredOff:
            [self fail:@"Bluetooth is turned off."];
            break;
        case CBManagerStateUnsupported:
            [self fail:@"Bluetooth LE is unavailable on this Mac."];
            break;
        case CBManagerStateResetting:
            [self.devices removeAllObjects];
            self.peripheral.delegate = nil;
            self.peripheral = nil;
            self.rx = nil;
            self.tx = nil;
            [self fail:@"Bluetooth reset. Reconnecting to the knob…"];
            break;
        default:
            break;
    }
}

- (void)centralManager:(CBCentralManager *)central didDiscoverPeripheral:(CBPeripheral *)peripheral
      advertisementData:(NSDictionary<NSString *, id> *)advertisementData RSSI:(NSNumber *)RSSI {
    if (!self.powered) return;
    self.devices[peripheral.identifier] = peripheral;
    self.notify(self.wake);
}

- (void)centralManager:(CBCentralManager *)central didConnectPeripheral:(CBPeripheral *)peripheral {
    if (self.failure) return;
    peripheral.delegate = self;
    [peripheral discoverServices:@[self.serviceID]];
}

- (void)centralManager:(CBCentralManager *)central didFailToConnectPeripheral:(CBPeripheral *)peripheral
      error:(NSError *)error {
    [self fail:error.localizedDescription ?: @"The Bluetooth knob could not connect."];
}

- (void)centralManager:(CBCentralManager *)central didDisconnectPeripheral:(CBPeripheral *)peripheral
      error:(NSError *)error {
    [self fail:error.localizedDescription ?: @"The Bluetooth knob disconnected."];
}

- (void)peripheral:(CBPeripheral *)peripheral didDiscoverServices:(NSError *)error {
    if (self.failure) return;
    for (CBService *service in peripheral.services) {
        if (!error && [service.UUID isEqual:self.serviceID]) {
            [peripheral discoverCharacteristics:@[self.rxID, self.txID] forService:service];
            return;
        }
    }
    [self fail:error.localizedDescription ?: @"The Bluetooth device has no knob service."];
}

- (void)peripheral:(CBPeripheral *)peripheral didDiscoverCharacteristicsForService:(CBService *)service
      error:(NSError *)error {
    if (self.failure) return;
    for (CBCharacteristic *characteristic in service.characteristics) {
        if ([characteristic.UUID isEqual:self.rxID]) self.rx = characteristic;
        if ([characteristic.UUID isEqual:self.txID]) self.tx = characteristic;
    }
    if (error || !(self.rx.properties & CBCharacteristicPropertyWrite) ||
        !(self.tx.properties & CBCharacteristicPropertyNotify)) {
        [self fail:error.localizedDescription ?: @"The Bluetooth device has no usable knob characteristics."];
        return;
    }
    [peripheral setNotifyValue:YES forCharacteristic:self.tx];
}

- (void)peripheral:(CBPeripheral *)peripheral didUpdateNotificationStateForCharacteristic:(CBCharacteristic *)characteristic
      error:(NSError *)error {
    if (characteristic != self.tx) return;
    if (error || !characteristic.isNotifying) {
        [self fail:error.localizedDescription ?: @"The knob refused Bluetooth notifications."];
    } else {
        self.ready = YES;
        self.notify(self.wake);
    }
}

- (void)peripheral:(CBPeripheral *)peripheral didUpdateValueForCharacteristic:(CBCharacteristic *)characteristic
      error:(NSError *)error {
    if (characteristic != self.tx) return;
    NSData *data = characteristic.value;
    if (error || !data.length || self.input.length + data.length > 65536) {
        [self fail:error.localizedDescription ?: @"Invalid or dropped Bluetooth notification."];
        return;
    }
    [self.input appendData:data];
    self.notify(self.wake);
}

- (void)peripheral:(CBPeripheral *)peripheral didWriteValueForCharacteristic:(CBCharacteristic *)characteristic
      error:(NSError *)error {
    if (characteristic != self.rx) return;
    if (!error) {
        self.writeResult = 1;
    } else if ([error.domain isEqualToString:CBATTErrorDomain] && error.code == CBATTErrorInsufficientResources) {
        self.writeResult = 2;
    } else {
        [self fail:error.localizedDescription];
    }
    self.notify(self.wake);
}
@end

void *detent_ble_start(const char *service, const char *rx, const char *tx, void *wake,
                       void (*notify)(void *), void (*releaseWake)(void *)) {
    @autoreleasepool {
        DetentBLE *session = [DetentBLE new];
        session.queue = dispatch_queue_create("detent.bluetooth", DISPATCH_QUEUE_SERIAL);
        session.serviceID = [CBUUID UUIDWithString:@(service)];
        session.rxID = [CBUUID UUIDWithString:@(rx)];
        session.txID = [CBUUID UUIDWithString:@(tx)];
        session.devices = [NSMutableDictionary new];
        session.input = [NSMutableData new];
        session.wake = wake;
        session.notify = notify;
        session.releaseWake = releaseWake;
        dispatch_sync(session.queue, ^{
            session.central = [[CBCentralManager alloc] initWithDelegate:session queue:session.queue
                                  options:@{CBCentralManagerOptionShowPowerAlertKey: @NO}];
            if (!session.central) [session fail:@"CoreBluetooth could not start."];
        });
        return (__bridge_retained void *)session;
    }
}

void detent_ble_close(void *handle) {
    @autoreleasepool {
        DetentBLE *session = (__bridge_transfer DetentBLE *)handle;
        dispatch_sync(session.queue, ^{
            session.central.delegate = nil;
            session.peripheral.delegate = nil;
            if (session.central.state == CBManagerStatePoweredOn) {
                [session.central stopScan];
                if (session.peripheral) [session.central cancelPeripheralConnection:session.peripheral];
            }
            session.peripheral = nil;
        });
    }
}

int detent_ble_state(void *handle, bool connected, char **failure) {
    DetentBLE *session = (__bridge DetentBLE *)handle;
    __block int result;
    dispatch_sync(session.queue, ^{
        if (session.failure) {
            *failure = strdup(session.failure.UTF8String);
            result = -1;
        } else {
            result = connected ? session.ready : session.powered;
        }
    });
    return result;
}

void detent_ble_devices(void *handle, void *context, void (*add)(void *, const char *, const char *)) {
    DetentBLE *session = (__bridge DetentBLE *)handle;
    dispatch_sync(session.queue, ^{
        for (CBPeripheral *device in session.devices.objectEnumerator) {
            add(context, device.identifier.UUIDString.UTF8String, device.name.UTF8String ?: "");
        }
    });
}

bool detent_ble_connect(void *handle, const char *identifier) {
    DetentBLE *session = (__bridge DetentBLE *)handle;
    __block bool found = false;
    dispatch_sync(session.queue, ^{
        NSUUID *uuid = [[NSUUID alloc] initWithUUIDString:@(identifier)];
        if (!uuid || session.failure) return;
        CBPeripheral *device = session.devices[uuid] ?: [session.central retrievePeripheralsWithIdentifiers:@[uuid]].firstObject;
        if (!device) return;
        found = true;
        [session.central stopScan];
        session.peripheral = device;
        [session.central connectPeripheral:device options:nil];
    });
    return found;
}

ptrdiff_t detent_ble_read(void *handle, uint8_t *out, size_t capacity) {
    DetentBLE *session = (__bridge DetentBLE *)handle;
    __block ptrdiff_t count;
    dispatch_sync(session.queue, ^{
        if (session.failure || !session.ready) {
            count = -1;
            return;
        }
        size_t size = MIN(capacity, session.input.length);
        if (size) {
            memcpy(out, session.input.bytes, size);
            [session.input replaceBytesInRange:NSMakeRange(0, size) withBytes:NULL length:0];
            if (session.input.length) session.notify(session.wake);
        }
        count = (ptrdiff_t)size;
    });
    return count;
}

size_t detent_ble_write(void *handle, const uint8_t *bytes, size_t size) {
    DetentBLE *session = (__bridge DetentBLE *)handle;
    __block size_t written = 0;
    dispatch_sync(session.queue, ^{
        if (session.failure || !session.ready) return;
        // Avoid ATT long writes. The no-response limit is the single ATT payload size.
        NSUInteger limit = [session.peripheral maximumWriteValueLengthForType:CBCharacteristicWriteWithoutResponse];
        written = MIN(size, MIN(limit, [session.peripheral maximumWriteValueLengthForType:CBCharacteristicWriteWithResponse]));
        if (!written) return;
        session.writeResult = 0;
        [session.peripheral writeValue:[NSData dataWithBytes:bytes length:written]
                   forCharacteristic:session.rx type:CBCharacteristicWriteWithResponse];
    });
    return written;
}

int detent_ble_write_result(void *handle) {
    DetentBLE *session = (__bridge DetentBLE *)handle;
    __block int result;
    dispatch_sync(session.queue, ^{
        result = session.failure ? -1 : session.writeResult;
    });
    return result;
}
